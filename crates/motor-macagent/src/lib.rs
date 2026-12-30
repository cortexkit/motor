//! Single-job guest execution using the shared macOS agent protocol.

pub use motor_macvm::{BootConfig, BuildConfig, Mount, read_boot_config};
use std::io::{self, Read};
#[cfg(unix)]
pub mod build_volume;
#[cfg(unix)]
mod go_proxy;
#[cfg(unix)]
pub mod mounts;

pub const VSOCK_PORT: u32 = 5000;
pub const CARGO_HOME: &str = "/opt/motor/job/cargo-home";
pub const BASH: &str = "/opt/motor/bin/bash";
pub const HOME: &str = "/Users/motorjob";
pub const PATH: &str =
    "/opt/motor/cargo/bin:/opt/motor/bun/bin:/opt/motor/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// Probe whole raw disks, requiring exactly one v2 boot metadata disk.
/// A matching header with corrupt metadata is an error, not a disk to skip.
pub fn find_boot_config<R: Read>(disks: impl IntoIterator<Item = R>) -> io::Result<BootConfig> {
    let mut found = None;
    for disk in disks {
        let Some(config) = motor_macvm::read_boot_candidate(disk)? else {
            continue;
        };
        if found.replace(config).is_some() {
            return Err(io::Error::other("multiple nonce disks"));
        }
    }
    found.ok_or_else(|| io::Error::other("nonce disk not found"))
}

#[cfg(test)]
mod nonce_tests {
    use super::*;
    const NONCE: &str = "0123456789abcdef0123456789abcdef";
    fn disk() -> Vec<u8> {
        motor_macvm::nonce_bytes(NONCE, &[], &BuildConfig::default()).unwrap()
    }
    #[test]
    fn discovery_uses_one_aligned_full_device_read() {
        struct Device(Vec<u8>);
        impl Read for Device {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                assert_eq!(out.len(), motor_macvm::NONCE_IMAGE_SIZE);
                assert_eq!(out.as_ptr() as usize % 4096, 0);
                out.copy_from_slice(&self.0);
                Ok(out.len())
            }
        }
        assert_eq!(find_boot_config([Device(disk())]).unwrap().nonce, NONCE);
    }
    #[test]
    fn v2_metadata_reader_is_shared_with_host_writer() {
        let bytes = disk();
        assert_eq!(read_boot_config(&bytes[..]).unwrap().nonce, NONCE);
        let mut old = bytes.clone();
        old[b"MOTOR-NONCE-V".len()] = b'1';
        assert!(read_boot_config(&old[..]).is_err());
        let mut corrupt = bytes;
        *corrupt.last_mut().unwrap() = 1;
        assert!(read_boot_config(&corrupt[..]).is_err());
    }
    #[test]
    fn discovers_exactly_one_v2_disk_and_rejects_corrupt_matching_disk() {
        let valid = disk();
        for disks in [
            vec![vec![0; 512], valid.clone()],
            vec![valid.clone(), vec![0; 512]],
        ] {
            assert_eq!(
                find_boot_config(disks.iter().map(|d| &d[..]))
                    .unwrap()
                    .nonce,
                NONCE
            );
        }
        assert!(
            find_boot_config([&[0; 512][..]])
                .unwrap_err()
                .to_string()
                .contains("not found")
        );
        assert!(
            find_boot_config([&valid[..], &valid[..]])
                .unwrap_err()
                .to_string()
                .contains("multiple")
        );
        let mut bad = valid.clone();
        bad[motor_macvm::NONCE_HEADER.len()] = b'g';
        assert!(find_boot_config([&bad[..], &valid[..]]).is_err());
    }
}

#[cfg(unix)]
mod execution {
    use super::*;
    use motor_winagent::{Frame, Peer, Profile, Protocol, Stream};
    use std::collections::BTreeMap;
    use std::os::unix::process::CommandExt;
    use std::os::unix::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::{ExitStatus, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::sync::mpsc;
    use tokio::task::{JoinHandle, JoinSet};

    const PIPE_EOF_LIMIT: Duration = Duration::from_secs(2);
    const ERROR_REPORT_LIMIT: Duration = Duration::from_secs(1);
    const OUTPUT_CHUNK: usize = 16 * 1024;
    type SharedProtocol = Arc<Mutex<Protocol>>;

    fn job_nofile_soft_limit(hard: libc::rlim_t) -> libc::rlim_t {
        hard.min(65_536)
    }

    fn set_job_nofile_limit() -> io::Result<()> {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        limit.rlim_cur = job_nofile_soft_limit(limit.rlim_max);
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn job_environment(
        caller: &BTreeMap<String, String>,
        tmpdir: &Path,
        cargo_home: &Path,
    ) -> BTreeMap<String, String> {
        let mut env: BTreeMap<_, _> = caller
            .iter()
            .filter(|(key, _)| motor_protocol::allowed_env(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        for (key, value) in [
            ("HOME", HOME.to_owned()),
            ("TMPDIR", tmpdir.to_string_lossy().into_owned()),
            ("PATH", PATH.to_owned()),
            ("RUSTUP_HOME", "/opt/motor/rustup".to_owned()),
            ("CARGO_HOME", cargo_home.to_string_lossy().into_owned()),
            // The build volume's fixed mount, so Cargo builds there whatever
            // the job does to the checkout's `target` link.
            ("CARGO_TARGET_DIR", motor_macvm::BUILD_MOUNT.to_owned()),
        ] {
            env.insert(key.to_owned(), value);
        }
        env
    }

    fn command_environment(
        command: &motor_winagent::Command,
        tmpdir: &Path,
        cargo_home: &Path,
    ) -> io::Result<BTreeMap<String, String>> {
        let mut env = job_environment(&command.env, tmpdir, cargo_home);
        // Keep Go's writable state on the attached private build volume, and
        // use the installed toolchain rather than downloading a replacement.
        let go = format!("{}/.go", motor_macvm::BUILD_MOUNT);
        env.extend([
            ("GOTOOLCHAIN".into(), "local".into()),
            ("GOPROXY".into(), crate::go_proxy::value(cargo_home).into()),
            ("GOCACHE".into(), format!("{go}/build")),
            ("GOMODCACHE".into(), format!("{go}/pkg/mod")),
            ("GOPATH".into(), go),
            (
                "GOMAXPROCS".into(),
                std::thread::available_parallelism()?.get().to_string(),
            ),
        ]);
        env.insert(
            "CK_REMOTE_SOURCE_COMMIT".into(),
            command.source_commit.clone(),
        );
        // The host strips caller-provided copies before adding its own verdict.
        if let Some(clean) = command
            .env
            .get("CK_REMOTE_SOURCE_CLEAN")
            .filter(|value| matches!(value.as_str(), "0" | "1"))
        {
            env.insert("CK_REMOTE_SOURCE_CLEAN".into(), clean.clone());
        }
        Ok(env)
    }

    #[derive(Clone, Copy)]
    struct User {
        uid: libc::uid_t,
        gid: libc::gid_t,
    }
    fn validate_user(user: User) -> io::Result<User> {
        if user.uid == 0 || user.gid == 0 {
            return Err(io::Error::other(
                "motorjob must have a non-root uid and gid",
            ));
        }
        Ok(user)
    }
    fn set_credentials(process: &mut tokio::process::Command, user: User) -> io::Result<()> {
        let user = validate_user(user)?;
        // std applies gid/uid and clears supplementary groups before resolving
        // current_dir; a pre_exec credential drop runs too late for that lookup.
        process.as_std_mut().gid(user.gid).uid(user.uid);
        // std clears the group list after it has set the gid. On macOS the list's
        // first entry is the effective gid, so clearing it as root puts root's
        // group back, and the command would start with it. Set the gid once more
        // in the child. It is no longer root by then, but an account may always
        // switch to its real gid.
        // The hook calls only libc credential functions and constructs OS errors.
        let gid = user.gid;
        unsafe {
            process.pre_exec(move || {
                if libc::setgid(gid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getegid() != gid {
                    return Err(io::Error::from_raw_os_error(libc::EPERM));
                }
                Ok(())
            });
        }
        Ok(())
    }
    /// After clearing, the group list must hold no supplementary group. macOS
    /// keeps the effective gid as the list's first entry even after
    /// setgroups(0, NULL), so a list of exactly [egid] counts as cleared; the
    /// child's own setgid replaces that entry before it runs.
    fn require_empty_groups(
        clear: impl FnOnce() -> io::Result<()>,
        groups: impl FnOnce() -> io::Result<Vec<libc::gid_t>>,
        egid: libc::gid_t,
    ) -> io::Result<()> {
        clear()?;
        let groups = groups()?;
        if !(groups.is_empty() || groups == [egid]) {
            return Err(io::Error::other(format!(
                "guest supplementary groups were not cleared: {groups:?} (egid {egid})"
            )));
        }
        Ok(())
    }

    enum KillScope {
        User(User),
        #[cfg(test)]
        ProcessGroup {
            pid: std::sync::atomic::AtomicI32,
            suppress: std::sync::atomic::AtomicBool,
            killed: tokio::sync::Notify,
        },
    }

    impl KillScope {
        fn kill(&self) -> io::Result<()> {
            match self {
                Self::User(user) => {
                    let user = validate_user(*user)?;
                    // A helper that dies from SIGKILL may have killed itself:
                    // macOS includes the sender in a non-root kill(-1). So the
                    // proof of success is that no job-uid process remains,
                    // not how the helper ended; repeat to catch late forks.
                    for _ in 0..KILL_SWEEPS {
                        let status = uid_kill_helper(user)?;
                        let self_killed =
                            libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL;
                        if status != 0 && !self_killed {
                            return Err(io::Error::other(kill_child_failure(status)));
                        }
                        if uid_processes(user.uid)? == 0 {
                            return Ok(());
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(io::Error::other(format!(
                        "motorjob processes remain after {KILL_SWEEPS} SIGKILL sweeps: {}",
                        uid_process_report(user.uid)
                    )))
                }
                #[cfg(test)]
                Self::ProcessGroup {
                    pid,
                    suppress,
                    killed,
                } => {
                    let pid = pid.load(std::sync::atomic::Ordering::SeqCst);
                    if suppress.load(std::sync::atomic::Ordering::SeqCst) {
                        if pid > 0 && unsafe { libc::kill(-pid, 0) } == 0 {
                            return Err(io::Error::other(
                                "job processes were running after the job ended",
                            ));
                        }
                        return Ok(());
                    }
                    if pid > 0 && unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
                        let error = io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::ESRCH) {
                            return Err(error);
                        }
                    }
                    killed.notify_one();
                    Ok(())
                }
            }
        }
    }

    impl KillScope {
        /// Sweeps the job account again and fails if any of its processes
        /// survives. Called after the build volume is unmounted and again
        /// after the returned files are placed. Processes do appear for the
        /// job account after the first sweep: launchd starts the per-user
        /// distnoted on demand around the unmount, and a system scheduler may
        /// start work the job registered. Each sweep kills them; only one that
        /// outlives the sweep fails the release. A process killed here may
        /// already have changed the returned copies, but only the way the job
        /// itself could have: the build volume is unmounted by then, and the
        /// copies are the job's own output.
        fn require_none(&self) -> io::Result<()> {
            match self {
                Self::User(user) => match self.kill().and_then(|()| uid_processes(user.uid))? {
                    0 => Ok(()),
                    count => Err(io::Error::other(format!(
                        "{count} motorjob processes were running after the job ended: {}",
                        uid_process_report(user.uid)
                    ))),
                },
                #[cfg(test)]
                Self::ProcessGroup { .. } => self.kill(),
            }
        }
    }

    const KILL_SWEEPS: usize = 10;

    /// Fork a child that drops to the job uid and sends a non-root kill(-1),
    /// which reaches every job-uid process, including descendants that left
    /// the shell's process group. The root agent never issues kill(-1) as root.
    /// Returns the child's wait status.
    fn uid_kill_helper(user: User) -> io::Result<libc::c_int> {
        unsafe {
            let pid = libc::fork();
            if pid == -1 {
                return Err(io::Error::last_os_error());
            }
            if pid == 0 {
                // Exit codes 1-3 name the failed credential step;
                // 100 + errno reports a failed kill.
                if libc::setgroups(0, std::ptr::null()) != 0 {
                    libc::_exit(1);
                }
                if libc::setgid(user.gid) != 0 {
                    libc::_exit(2);
                }
                if libc::setuid(user.uid) != 0 {
                    libc::_exit(3);
                }
                if libc::kill(-1, libc::SIGKILL) == 0 {
                    libc::_exit(0);
                }
                let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
                libc::_exit(if errno == libc::ESRCH {
                    0
                } else {
                    100 + errno.min(155)
                });
            }
            let mut status = 0;
            loop {
                if libc::waitpid(pid, &mut status, 0) != -1 {
                    return Ok(status);
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }

    /// Count live processes whose real uid is `uid`.
    #[cfg(target_os = "macos")]
    fn uid_processes(uid: libc::uid_t) -> io::Result<usize> {
        // PROC_UID_ONLY from <sys/proc_info.h>; not exported by the libc crate.
        const PROC_UID_ONLY: u32 = 4;
        let mut pids = vec![0 as libc::pid_t; 4096];
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_UID_ONLY,
                uid,
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<libc::pid_t>()) as i32,
            )
        };
        if bytes < 0 {
            return Err(io::Error::last_os_error());
        }
        let count = bytes as usize / std::mem::size_of::<libc::pid_t>();
        Ok(pids[..count].iter().filter(|pid| **pid > 0).count())
    }

    /// Names the processes `uid_processes` counts, for the release-failure
    /// reason: pid, parent pid, BSD status (5 is a zombie) and executable
    /// path, at most eight. The path is the kernel's record of the image, not
    /// anything the process reports about itself.
    #[cfg(target_os = "macos")]
    fn uid_process_report(uid: libc::uid_t) -> String {
        const PROC_UID_ONLY: u32 = 4;
        let mut pids = vec![0 as libc::pid_t; 4096];
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_UID_ONLY,
                uid,
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<libc::pid_t>()) as i32,
            )
        };
        if bytes < 0 {
            return format!("(listing failed: {})", io::Error::last_os_error());
        }
        let count = bytes as usize / std::mem::size_of::<libc::pid_t>();
        let mut parts = Vec::new();
        for &pid in pids[..count].iter().filter(|pid| **pid > 0).take(8) {
            let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
            let read = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    size,
                )
            };
            let (ppid, status) = if read == size {
                (info.pbi_ppid.to_string(), info.pbi_status.to_string())
            } else {
                ("?".into(), "?".into())
            };
            let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            let length =
                unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
            let path = if length > 0 {
                String::from_utf8_lossy(&path[..length as usize]).into_owned()
            } else {
                "?".into()
            };
            parts.push(format!("pid={pid} ppid={ppid} status={status} path={path}"));
        }
        parts.join("; ")
    }

    #[cfg(not(target_os = "macos"))]
    fn uid_process_report(_uid: libc::uid_t) -> String {
        String::new()
    }

    /// Count live processes owned by `uid` (portable fallback for builds
    /// that aren't the macOS guest).
    #[cfg(not(target_os = "macos"))]
    fn uid_processes(uid: libc::uid_t) -> io::Result<usize> {
        use std::os::unix::fs::MetadataExt;
        let mut count = 0;
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
                && entry.metadata().is_ok_and(|m| m.uid() == uid)
            {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Describe how the uid-scoped kill helper ended, for the agent's error.
    fn kill_child_failure(status: libc::c_int) -> String {
        if libc::WIFSIGNALED(status) {
            return format!(
                "motorjob SIGKILL helper died from signal {}",
                libc::WTERMSIG(status)
            );
        }
        match libc::WEXITSTATUS(status) {
            1 => "motorjob SIGKILL helper could not clear groups".into(),
            2 => "motorjob SIGKILL helper could not set gid".into(),
            3 => "motorjob SIGKILL helper could not set uid".into(),
            code if code >= 100 => format!(
                "motorjob SIGKILL failed: {}",
                io::Error::from_raw_os_error(code - 100)
            ),
            code => format!("motorjob SIGKILL helper exited with status {code}"),
        }
    }

    /// The files that record the exit code of each part of a pipeline, removed
    /// when dropped. The folder belongs to root in a sticky directory, so the job
    /// account can read the recorder and overwrite the record's contents, but
    /// can replace neither.
    struct Recording {
        directory: tempfile::TempDir,
    }
    impl Recording {
        fn new(root: &Path, owner: Option<User>) -> io::Result<Self> {
            use motor_winagent::pipestatus::{RECORD_FILE, RECORDER_FILE, blank, recorder};
            use std::os::unix::fs::PermissionsExt;
            let directory = tempfile::Builder::new()
                .prefix("motor-pipestatus-")
                .tempdir_in(root)?;
            let record = directory.path().join(RECORD_FILE);
            let text = record
                .to_str()
                .and_then(recorder)
                .ok_or_else(|| io::Error::other("pipeline record path needs quoting"))?;
            std::fs::write(&record, blank())?;
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600))?;
            if let Some(owner) = owner {
                std::os::unix::fs::chown(&record, Some(owner.uid), Some(owner.gid))?;
            }
            let recorder = directory.path().join(RECORDER_FILE);
            std::fs::write(&recorder, text)?;
            std::fs::set_permissions(&recorder, std::fs::Permissions::from_mode(0o444))?;
            // Last: until now nobody but the agent could enter the folder.
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755))?;
            Ok(Self { directory })
        }
        fn recorder(&self) -> PathBuf {
            self.directory
                .path()
                .join(motor_winagent::pipestatus::RECORDER_FILE)
        }
        fn read(&self) -> io::Result<Option<Vec<i32>>> {
            use std::os::unix::fs::OpenOptionsExt;
            let record = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(
                    self.directory
                        .path()
                        .join(motor_winagent::pipestatus::RECORD_FILE),
                )?;
            motor_winagent::pipestatus::read(record)
        }
    }

    struct Cleanup(Arc<KillScope>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.0.kill();
        }
    }

    struct Task<T>(JoinHandle<T>);
    impl<T> Drop for Task<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    struct Settings {
        shell: PathBuf,
        cargo_home: PathBuf,
        temporary_root: PathBuf,
        scope: Arc<KillScope>,
        /// Mounted at `BUILD_MOUNT` before the command and unmounted before its
        /// exit is reported. Only tests run without one.
        build: Option<Box<dyn crate::build_volume::BuildVolume>>,
        /// Tests make the agent's own stderr appends fail.
        #[cfg(test)]
        fail_stderr_notes: bool,
    }

    /// Only the root launch daemon calls this entry point. Tests use a private
    /// process group instead of the real job uid, so they cannot kill other jobs.
    /// `mounts` is the verified boot map; its workspace share holds the
    /// checkout's `target` link, and its cargo-home share receives returned files.
    pub async fn serve_guest<S>(
        stream: S,
        nonce: String,
        cargo_home: PathBuf,
        mounts: &[Mount],
        build: BuildConfig,
    ) -> io::Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        if unsafe { libc::geteuid() } != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "agent must run as root",
            ));
        }
        // uid() clears groups in the child before chdir, but std tolerates
        // EPERM from that clearing. Empty the daemon's groups first and fail
        // closed here so no child can inherit a privileged supplementary group.
        require_empty_groups(
            || {
                if unsafe { libc::setgroups(0, std::ptr::null()) } != 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            },
            || {
                let mut groups = vec![0 as libc::gid_t; 64];
                let count = unsafe { libc::getgroups(groups.len() as i32, groups.as_mut_ptr()) };
                if count < 0 {
                    return Err(io::Error::last_os_error());
                }
                groups.truncate(count as usize);
                Ok(groups)
            },
            unsafe { libc::getegid() },
        )?;
        // Copy the passwd fields before another libc lookup can reuse its storage.
        let user = unsafe {
            let entry = libc::getpwnam(c"motorjob".as_ptr());
            if entry.is_null() || (*entry).pw_uid == 0 {
                return Err(io::Error::other("unprivileged motorjob account missing"));
            }
            validate_user(User {
                uid: (*entry).pw_uid,
                gid: (*entry).pw_gid,
            })?
        };
        #[cfg(target_os = "macos")]
        let volume: Box<dyn crate::build_volume::BuildVolume> = Box::new(
            crate::build_volume::Native::new(mounts, build, user.uid, user.gid)?,
        );
        #[cfg(not(target_os = "macos"))]
        let volume: Box<dyn crate::build_volume::BuildVolume> = {
            let _ = (mounts, build);
            Box::new(crate::build_volume::Unsupported)
        };
        serve(
            stream,
            nonce,
            Settings {
                shell: BASH.into(),
                cargo_home,
                temporary_root: "/var/tmp".into(),
                scope: Arc::new(KillScope::User(user)),
                build: Some(volume),
                #[cfg(test)]
                fail_stderr_notes: false,
            },
        )
        .await
    }

    // The async transport processes one bounded frame at a time in each direction;
    // shared protocol code handles JSON decoding and state transitions.
    async fn receive<R: AsyncRead + Unpin>(
        reader: &mut R,
        protocol: &SharedProtocol,
    ) -> io::Result<Frame> {
        let frame = read_frame(reader).await?;
        protocol.lock().unwrap().accept(Peer::Host, &frame)?;
        Ok(frame)
    }

    async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Frame> {
        let mut header = [0; 4];
        reader.read_exact(&mut header).await?;
        let length = u32::from_be_bytes(header) as usize;
        if length == 0 || length > motor_winagent::MAX_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid frame length",
            ));
        }
        let mut bytes = vec![0; length + 4];
        bytes[..4].copy_from_slice(&header);
        reader.read_exact(&mut bytes[4..]).await?;
        Ok(motor_winagent::read_frame(&mut &bytes[..])?.expect("complete frame"))
    }

    async fn receive_cancel<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<()> {
        // Cancel is the only host frame allowed after TreeEnd and changes no
        // protocol state. Keep a rejected control from poisoning the output
        // side before it can report why the session is ending.
        match read_frame(reader).await? {
            Frame::Cancel {} => Ok(()),
            _ => Err(io::Error::other("unexpected host frame")),
        }
    }

    async fn send<W: AsyncWrite + Unpin>(
        writer: &mut W,
        protocol: &SharedProtocol,
        frame: Frame,
    ) -> io::Result<()> {
        protocol.lock().unwrap().accept(Peer::Agent, &frame)?;
        let mut bytes = Vec::new();
        motor_winagent::write_frame(&mut bytes, &frame)?;
        writer.write_all(&bytes).await?;
        writer.flush().await
    }

    enum Output {
        Chunk(Stream, usize),
        StderrLine(String),
        Abort(String),
        Terminal(Box<Completion>),
    }

    struct Completion {
        release: Option<Frame>,
        status: Frame,
    }

    /// Lines the agent adds to the job's standard error after the command's
    /// own output: diagnostics and the reason a release failed. Best effort:
    /// a failed write, such as on a full /var/tmp, loses only these lines,
    /// never the build disk's release report or the command's status, which
    /// are sent from memory. After a failure nothing more is appended, so a
    /// partly written line is never announced to the reader.
    struct StderrNotes {
        file: tokio::fs::File,
        path: PathBuf,
        working: bool,
        /// Tests make every append fail, as a full disk would.
        #[cfg(test)]
        fail: bool,
    }
    impl StderrNotes {
        async fn append_line(&mut self, output: &mpsc::UnboundedSender<Output>, mut line: String) {
            if !self.working {
                return;
            }
            // The command may leave stderr without a newline; don't join its
            // last line or add a blank line after already terminated output.
            if !ends_line(&self.path).unwrap_or(false) {
                line.insert(0, '\n');
            }
            #[cfg(test)]
            let fail = self.fail;
            #[cfg(not(test))]
            let fail = false;
            let result = if fail {
                Err(io::Error::other("injected stderr spool failure"))
            } else {
                match self.file.write_all(line.as_bytes()).await {
                    Ok(()) => self.file.flush().await,
                    Err(error) => Err(error),
                }
            };
            match result {
                Ok(()) => {
                    let _ = output.send(Output::Chunk(Stream::Stderr, line.len()));
                }
                Err(error) => {
                    self.working = false;
                    eprintln!(
                        "motor-macagent: the job's standard error could not be appended: {error}"
                    );
                }
            }
        }
    }

    async fn drain<R: AsyncRead + Unpin>(
        mut pipe: R,
        mut spool: tokio::fs::File,
        stream: Stream,
        output: mpsc::UnboundedSender<Output>,
    ) -> io::Result<()> {
        let mut bytes = vec![0; OUTPUT_CHUNK];
        loop {
            let count = pipe.read(&mut bytes).await?;
            if count == 0 {
                return Ok(());
            }
            spool.write_all(&bytes[..count]).await?;
            // Flush the async file adapter before publishing a readable range.
            spool.flush().await?;
            output
                .send(Output::Chunk(stream, count))
                .map_err(|_| io::Error::other("output closed"))?;
        }
    }

    async fn forward<W: AsyncWrite + Unpin>(
        mut writer: W,
        protocol: SharedProtocol,
        mut stdout: tokio::fs::File,
        mut stderr: tokio::fs::File,
        mut output: mpsc::UnboundedReceiver<Output>,
    ) -> io::Result<()> {
        let mut stderr_ends_line = true;
        let result = async {
            send(&mut writer, &protocol, Frame::Started {}).await?;
            while let Some(event) = output.recv().await {
                let frame = match event {
                    Output::Chunk(stream, count) => {
                        let mut bytes = vec![0; count];
                        let file = match stream {
                            Stream::Stdout => &mut stdout,
                            Stream::Stderr => &mut stderr,
                        };
                        file.read_exact(&mut bytes).await?;
                        Frame::Output { stream, bytes }
                    }
                    Output::StderrLine(line) => stderr_frame(line, stderr_ends_line),
                    Output::Abort(reason) => return Err(io::Error::other(reason)),
                    Output::Terminal(completion) => {
                        let Completion { release, status } = *completion;
                        if let Some(release) = release {
                            send(&mut writer, &protocol, release).await?;
                        }
                        return send(&mut writer, &protocol, status).await;
                    }
                };
                if let Frame::Output {
                    stream: Stream::Stderr,
                    bytes,
                } = &frame
                    && let Some(&last) = bytes.last()
                {
                    stderr_ends_line = last == b'\n';
                }
                send(&mut writer, &protocol, frame).await?;
            }
            Err(io::Error::other(
                "output_incomplete: missing terminal status",
            ))
        }
        .await;
        if let Err(error) = result {
            // Only the writer knows where the output stopped. Sending from
            // memory lets it report a broken spool without reading it again.
            if protocol.lock().unwrap().state() == motor_winagent::State::Running {
                let frame = stderr_frame(error_line(&error), stderr_ends_line);
                let _ =
                    tokio::time::timeout(ERROR_REPORT_LIMIT, send(&mut writer, &protocol, frame))
                        .await;
            }
            return Err(error);
        }
        writer.shutdown().await
    }

    fn stderr_frame(mut line: String, ends_line: bool) -> Frame {
        if !ends_line {
            line.insert(0, '\n');
        }
        Frame::Output {
            stream: Stream::Stderr,
            bytes: line.into_bytes(),
        }
    }

    fn error_line(error: &io::Error) -> String {
        format!("motor: {}\n", short_reason(error))
    }

    fn termination(status: ExitStatus) -> io::Result<Frame> {
        if let Some(signal) = status.signal() {
            Ok(Frame::Signal { signal })
        } else if let Some(code) = status.code() {
            Ok(Frame::exit(code as u32))
        } else {
            Err(io::Error::other("unrecognized command status"))
        }
    }

    /// The one stderr line that tells the caller why the build disk could not
    /// be `action` (mounted or released). Tool output in the error may span
    /// lines; it is folded onto one and cut short, so that the host, which
    /// keeps only the end of a job's standard error, still sees how it starts.
    fn build_disk_failure(action: &str, error: &io::Error) -> String {
        const MAX_REASON_CHARS: usize = 1024;
        let mut reason = error
            .to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if let Some((cut, _)) = reason.char_indices().nth(MAX_REASON_CHARS) {
            reason.truncate(cut);
            reason.push_str(" [truncated]");
        }
        format!("motor: the build disk could not be {action}: {reason}\n")
    }

    /// The reason sent in `BuildRelease` or a final diagnostic, folded onto
    /// one line and cut to `MAX_RELEASE_REASON_BYTES` on a character boundary.
    fn short_reason(error: &io::Error) -> String {
        let mut reason = error
            .to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let mut end = reason.len().min(motor_winagent::MAX_RELEASE_REASON_BYTES);
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        reason.truncate(end);
        reason
    }

    /// Whether the spooled output at `path` is empty or ends with a newline.
    fn ends_line(path: &Path) -> io::Result<bool> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(path)?;
        if file.metadata()?.len() == 0 {
            return Ok(true);
        }
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8];
        file.read_exact(&mut last)?;
        Ok(last[0] == b'\n')
    }

    async fn serve<S>(stream: S, nonce: String, mut settings: Settings) -> io::Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let protocol = Arc::new(Mutex::new(Protocol::with_profile(Profile::Macos, &nonce)?));
        let (mut reader, mut writer) = tokio::io::split(stream);
        send(
            &mut writer,
            &protocol,
            Frame::Hello {
                version: Profile::Macos.version(),
                nonce,
            },
        )
        .await?;
        let Frame::TreeEnd { command } = receive(&mut reader, &protocol).await? else {
            return Err(io::Error::other("expected command"));
        };
        // No job code runs until the build volume is mounted. A failure
        // runs no command: the caller gets the reason as one stderr line, which
        // the protocol only carries after Started, and the session then closes
        // without Exit, so the host publishes nothing.
        let notice = match settings.build.as_mut().map(|volume| volume.attach()) {
            Some(Ok(notice)) => notice,
            Some(Err(error)) => {
                eprintln!("motor-macagent: the build disk could not be mounted: {error}");
                send(&mut writer, &protocol, Frame::Started {}).await?;
                send(
                    &mut writer,
                    &protocol,
                    Frame::Output {
                        stream: Stream::Stderr,
                        bytes: build_disk_failure("mounted", &error).into_bytes(),
                    },
                )
                .await?;
                writer.shutdown().await?;
                return Err(error);
            }
            None => None,
        };
        let tmpdir = tempfile::Builder::new()
            .prefix("motor-job-")
            .tempdir_in(&settings.temporary_root)?;
        // Reopen by name for independent offsets; dup/try_clone would share the
        // writer's seek position. These root-owned files isolate pipe draining
        // from host backpressure without buffering the command's output in RAM.
        let stdout = tempfile::NamedTempFile::new_in(&settings.temporary_root)?;
        let stderr = tempfile::NamedTempFile::new_in(&settings.temporary_root)?;
        let stdout_write = tokio::fs::File::from_std(stdout.reopen()?);
        let stderr_write = tokio::fs::File::from_std(stderr.reopen()?);
        let stdout_read = tokio::fs::File::from_std(stdout.reopen()?);
        let stderr_read = tokio::fs::File::from_std(stderr.reopen()?);
        // Appends after everything the pipe readers wrote, for a line the agent
        // adds once the command's own output has ended.
        let mut notes = StderrNotes {
            file: tokio::fs::File::from_std(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(stderr.path())?,
            ),
            path: stderr.path().to_owned(),
            working: true,
            #[cfg(test)]
            fail: settings.fail_stderr_notes,
        };
        let mut process = tokio::process::Command::new(&settings.shell);
        process
            .arg("-c")
            .arg(&command.command)
            .current_dir(&command.cwd)
            .env_clear()
            .envs(command_environment(
                &command,
                tmpdir.path(),
                &settings.cargo_home,
            )?)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match &*settings.scope {
            KillScope::User(user) => {
                let user = validate_user(*user)?;
                let path = std::ffi::CString::new(tmpdir.path().as_os_str().as_encoded_bytes())?;
                if unsafe { libc::chown(path.as_ptr(), user.uid, user.gid) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                set_credentials(&mut process, user)?;
            }
            #[cfg(test)]
            KillScope::ProcessGroup { .. } => {
                process.as_std_mut().process_group(0);
            }
        }
        // The report is optional: without the files the job runs unrecorded.
        let recording = if motor_winagent::pipestatus::requested(&command) {
            let owner = match &*settings.scope {
                KillScope::User(user) => Some(*user),
                #[cfg(test)]
                KillScope::ProcessGroup { .. } => None,
            };
            Recording::new(&settings.temporary_root, owner)
                .inspect_err(|error| {
                    eprintln!("motor-macagent: pipeline exit codes will not be recorded: {error}");
                })
                .ok()
        } else {
            None
        };
        if let Some(recording) = &recording {
            process.env("BASH_ENV", recording.recorder());
        }
        // Raise only the child's soft limit so file-heavy builds do not inherit
        // launchd's 256 default. pre_exec runs after std drops credentials;
        // staying within the inherited hard limit needs no privilege.
        // The hook calls only libc limit functions and constructs OS errors.
        unsafe { process.pre_exec(set_job_nofile_limit) };
        let mut child = process.spawn()?;
        if let Some(volume) = settings.build.as_mut() {
            volume.command_started();
        }
        #[cfg(test)]
        if let KillScope::ProcessGroup { pid, .. } = &*settings.scope {
            pid.store(
                child.id().unwrap() as i32,
                std::sync::atomic::Ordering::SeqCst,
            );
        }
        let _cleanup = Cleanup(settings.scope.clone());
        let (output_tx, output_rx) = mpsc::unbounded_channel();
        // Queue the notice ahead of the pipe readers so it reaches the job's
        // log before any command output, even if the spool cannot be written.
        if let Some(notice) = notice {
            let _ = output_tx.send(Output::StderrLine(notice));
        }
        let mut pipes = JoinSet::new();
        pipes.spawn(drain(
            child.stdout.take().unwrap(),
            stdout_write,
            Stream::Stdout,
            output_tx.clone(),
        ));
        pipes.spawn(drain(
            child.stderr.take().unwrap(),
            stderr_write,
            Stream::Stderr,
            output_tx.clone(),
        ));
        let mut forwarding = Task(tokio::spawn(forward(
            writer,
            protocol,
            stdout_read,
            stderr_read,
            output_rx,
        )));
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let input = Task(tokio::spawn(async move {
            loop {
                let message = receive_cancel(&mut reader).await;
                let failed = message.is_err();
                if control_tx.send(message).is_err() || failed {
                    break;
                }
            }
        }));
        let mut forwarding_finished = false;
        let result = async {
            let mut status = None;
            let mut sweep_failed = false;
            let mut eof_deadline = None;
            while status.is_none() || !pipes.is_empty() {
                tokio::select! {
                    result = child.wait(), if status.is_none() => {
                        status = Some(result?);
                        sweep_failed = settings.scope.kill().is_err();
                        eof_deadline = Some(tokio::time::Instant::now() + PIPE_EOF_LIMIT);
                    }
                    result = pipes.join_next(), if !pipes.is_empty() => {
                        result.unwrap().map_err(io::Error::other)??;
                    }
                    result = &mut forwarding.0 => {
                        forwarding_finished = true;
                        result.map_err(io::Error::other)??;
                        return Err(io::Error::other("output stopped before terminal status"));
                    }
                    message = control_rx.recv() => {
                        message.ok_or_else(|| io::Error::other("control channel closed"))??;
                        settings.scope.kill()?;
                    }
                    _ = async { tokio::time::sleep_until(eof_deadline.unwrap()).await }, if eof_deadline.is_some() && !pipes.is_empty() => {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "output_incomplete: pipe did not reach EOF after SIGKILL"));
                    }
                }
            }
            Ok((termination(status.unwrap())?, sweep_failed))
        }.await;
        // Once the command and its pipes are done, no late control message
        // should interrupt delivery of the release report or status.
        drop(input);
        let (mut status, sweep_failed) = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                pipes.abort_all();
                if !forwarding_finished
                    && output_tx.send(Output::Abort(short_reason(&error))).is_ok()
                {
                    // Don't wait indefinitely if the host has stopped reading.
                    let _ = tokio::time::timeout(ERROR_REPORT_LIMIT, &mut forwarding.0).await;
                }
                return Err(error);
            }
        };
        if let (Frame::Exit { pipestatus, .. }, Some(recording)) = (&mut status, &recording) {
            *pipestatus = recording.read().unwrap_or_else(|error| {
                eprintln!("motor-macagent: pipeline exit codes unavailable: {error}");
                None
            });
        }
        // Launchd can respawn per-user services for the job account. Retry a
        // failed sweep before allowing detach to copy files or unmount.
        let cleanup = if sweep_failed || settings.build.is_none() {
            settings.scope.require_none()
        } else {
            Ok(())
        };
        let (release, failure) = if let Some(volume) = settings.build.as_mut() {
            use crate::build_volume::DetachFailure;

            if let Some(diagnostic) = volume.watch_report() {
                notes.append_line(&output_tx, diagnostic).await;
            }
            let result = cleanup
                .map_err(|error| DetachFailure {
                    error,
                    diagnostic: None,
                })
                .and_then(|()| volume.detach(&|| settings.scope.require_none()));
            for line in volume.take_guard_lines() {
                notes.append_line(&output_tx, line).await;
            }
            match result {
                Ok(()) => (
                    Some(Frame::BuildRelease {
                        released: true,
                        reason: String::new(),
                    }),
                    None,
                ),
                Err(DetachFailure { error, diagnostic }) => {
                    eprintln!("motor-macagent: the build disk could not be released: {error}");
                    if let Some(diagnostic) = diagnostic {
                        notes.append_line(&output_tx, diagnostic).await;
                    }
                    notes
                        .append_line(&output_tx, build_disk_failure("released", &error))
                        .await;
                    let reason = short_reason(&error);
                    (
                        Some(Frame::BuildRelease {
                            released: false,
                            reason,
                        }),
                        Some(error),
                    )
                }
            }
        } else {
            let failure = cleanup.err();
            if let Some(error) = &failure {
                let _ = output_tx.send(Output::StderrLine(error_line(error)));
            }
            (None, failure)
        };
        #[cfg(any(target_os = "macos", test))]
        if let Some(query) = settings.build.as_mut().and_then(|v| v.take_unmount_log()) {
            // The host stops the VM as soon as it reads the terminal status,
            // so a later result would be lost. Only a fault starts a query,
            // and its deadline runs from the first bad look, not from here.
            let lines = crate::build_volume::unmount_log::report_lines(
                query
                    .await
                    .unwrap_or_else(|error| Err(io::Error::other(error))),
            );
            if !lines.is_empty() {
                let _ = output_tx.send(Output::StderrLine(lines));
            }
        }
        let _ = output_tx.send(Output::Terminal(Box::new(Completion { release, status })));
        (&mut forwarding.0).await.map_err(io::Error::other)??;
        failure.map_or(Ok(()), Err)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
        use tokio::io::DuplexStream;

        const NONCE: &str = "0123456789abcdef0123456789abcdef";
        #[test]
        fn job_nofile_soft_limit_is_capped_by_the_inherited_hard_limit() {
            for (hard, soft) in [
                (0, 0),
                (256, 256),
                (65_535, 65_535),
                (65_536, 65_536),
                (65_537, 65_536),
                (524_288, 65_536),
                (libc::RLIM_INFINITY, 65_536),
            ] {
                assert_eq!(job_nofile_soft_limit(hard), soft);
                assert!(job_nofile_soft_limit(hard) <= hard);
            }
        }

        #[test]
        fn job_nofile_limit_raises_only_the_child_soft_limit() {
            let mut process = std::process::Command::new("/bin/bash");
            process.args(["-c", "ulimit -Sn; ulimit -Hn"]);
            // Restrict only the forked child, not the test runner or other tests.
            unsafe {
                process.pre_exec(|| {
                    let limit = libc::rlimit {
                        rlim_cur: 128,
                        rlim_max: 256,
                    };
                    if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
                process.pre_exec(set_job_nofile_limit);
            }
            let output = process.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, b"256\n256\n");
        }

        #[test]
        fn root_uid_or_primary_gid_is_rejected() {
            for user in [User { uid: 0, gid: 20 }, User { uid: 501, gid: 0 }] {
                assert!(validate_user(user).is_err());
            }
            assert!(validate_user(User { uid: 501, gid: 20 }).is_ok());
        }
        #[test]
        fn supplementary_group_clear_failure_is_fatal() {
            assert!(
                require_empty_groups(
                    || Err(io::Error::from_raw_os_error(libc::EPERM)),
                    || Ok(vec![]),
                    0
                )
                .is_err()
            );
            assert!(require_empty_groups(|| Ok(()), || Ok(vec![]), 0).is_ok());
            // Measured on macOS 27 as root: setgroups(0, NULL) leaves [egid].
            assert!(require_empty_groups(|| Ok(()), || Ok(vec![0]), 0).is_ok());
            assert!(require_empty_groups(|| Ok(()), || Ok(vec![0, 80]), 0).is_err());
            assert!(require_empty_groups(|| Ok(()), || Ok(vec![80]), 0).is_err());
        }
        #[cfg(target_os = "macos")]
        #[tokio::test]
        #[ignore = "operator: root inside disposable guest with motorjob; never on the host"]
        async fn macos_qualification_drop_precedes_cwd_resolution() {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::env::var("MOTOR_MACOS_GUEST_QUALIFICATION").as_deref(),
                Ok("1")
            );
            assert_eq!(unsafe { libc::geteuid() }, 0);
            let entry = unsafe { libc::getpwnam(c"motorjob".as_ptr()) };
            assert!(!entry.is_null());
            let user = validate_user(unsafe {
                User {
                    uid: (*entry).pw_uid,
                    gid: (*entry).pw_gid,
                }
            })
            .unwrap();
            let scratch = cortexkit_test_support::scratch_root();
            std::fs::create_dir_all(&scratch).unwrap();
            let root = tempfile::tempdir_in(scratch).unwrap();
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut command = tokio::process::Command::new(BASH);
            command.args(["-c", "exit 0"]).current_dir(root.path());
            set_credentials(&mut command, user).unwrap();
            assert_eq!(
                command.spawn().unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        #[cfg(target_os = "macos")]
        #[tokio::test]
        #[ignore = "operator: root inside disposable guest with motorjob; never on the host"]
        async fn macos_qualification_command_keeps_no_right_of_root() {
            assert_eq!(
                std::env::var("MOTOR_MACOS_GUEST_QUALIFICATION").as_deref(),
                Ok("1")
            );
            assert_eq!(unsafe { libc::geteuid() }, 0);
            let entry = unsafe { libc::getpwnam(c"motorjob".as_ptr()) };
            assert!(!entry.is_null());
            let (uid, gid) = unsafe { ((*entry).pw_uid, (*entry).pw_gid) };
            let mut command = tokio::process::Command::new(BASH);
            command.args([
                "-c",
                "/bin/ps -o ruid=,uid=,svuid=,rgid=,gid=,svgid= -p $$; :",
            ]);
            set_credentials(&mut command, User { uid, gid }).unwrap();
            let output = command.output().await.unwrap();
            let ids: Vec<u32> = String::from_utf8(output.stdout)
                .unwrap()
                .split_whitespace()
                .map(|id| id.parse().unwrap())
                .collect();
            assert_eq!(ids, [uid, uid, uid, gid, gid, gid]);
        }

        struct Fixture {
            host: DuplexStream,
            agent: Task<io::Result<()>>,
            scope: Arc<KillScope>,
            _directory: tempfile::TempDir,
        }
        impl Drop for Fixture {
            fn drop(&mut self) {
                if let KillScope::ProcessGroup { suppress, .. } = &*self.scope {
                    suppress.store(false, Ordering::SeqCst);
                }
                let _ = self.scope.kill();
            }
        }

        async fn host_send(host: &mut DuplexStream, frame: Frame) {
            let mut bytes = Vec::new();
            motor_winagent::write_frame(&mut bytes, &frame).unwrap();
            host.write_all(&bytes).await.unwrap();
        }
        async fn host_receive(host: &mut DuplexStream) -> io::Result<Option<Frame>> {
            let mut header = [0; 4];
            if host.read(&mut header[..1]).await? == 0 {
                return Ok(None);
            }
            host.read_exact(&mut header[1..]).await?;
            let length = u32::from_be_bytes(header) as usize;
            assert!(length <= motor_winagent::MAX_FRAME_BYTES);
            let mut bytes = vec![0; 4 + length];
            bytes[..4].copy_from_slice(&header);
            host.read_exact(&mut bytes[4..]).await?;
            motor_winagent::read_frame(&mut &bytes[..])
        }

        /// As `start`, but the runner sends `request` as the reserved
        /// environment entry that asks for the pipeline's exit codes.
        async fn start_recorded(command: &str, request: &str) -> Fixture {
            let request = BTreeMap::from([(
                motor_winagent::pipestatus::REQUEST_ENV.to_owned(),
                request.to_owned(),
            )]);
            let mut fixture = launch_with(command, false, false, request, |_| None).await;
            assert_eq!(
                host_receive(&mut fixture.host).await.unwrap(),
                Some(Frame::Started {})
            );
            fixture
        }

        async fn start(command: &str, suppress_kill: bool) -> Fixture {
            let mut fixture = launch(command, suppress_kill, |_| None).await;
            assert_eq!(
                host_receive(&mut fixture.host).await.unwrap(),
                Some(Frame::Started {})
            );
            fixture
        }

        /// Starts the agent and sends the command, before any Started frame.
        async fn launch(
            command: &str,
            suppress_kill: bool,
            build: impl FnOnce(&Path) -> Option<Box<dyn crate::build_volume::BuildVolume>>,
        ) -> Fixture {
            launch_full(command, suppress_kill, false, build).await
        }

        /// As `launch`; with `fail_notes`, every line the agent appends to the
        /// job's standard error fails to be written, as on a full disk.
        async fn launch_full(
            command: &str,
            suppress_kill: bool,
            fail_notes: bool,
            build: impl FnOnce(&Path) -> Option<Box<dyn crate::build_volume::BuildVolume>>,
        ) -> Fixture {
            launch_with(command, suppress_kill, fail_notes, BTreeMap::new(), build).await
        }

        async fn launch_with(
            command: &str,
            suppress_kill: bool,
            fail_notes: bool,
            env: BTreeMap<String, String>,
            build: impl FnOnce(&Path) -> Option<Box<dyn crate::build_volume::BuildVolume>>,
        ) -> Fixture {
            launch_with_cargo_home(command, suppress_kill, fail_notes, env, build, |_| {
                CARGO_HOME.into()
            })
            .await
        }

        async fn launch_with_cargo_home(
            command: &str,
            suppress_kill: bool,
            fail_notes: bool,
            env: BTreeMap<String, String>,
            build: impl FnOnce(&Path) -> Option<Box<dyn crate::build_volume::BuildVolume>>,
            cargo_home: impl FnOnce(&Path) -> PathBuf,
        ) -> Fixture {
            let root = cortexkit_test_support::scratch_root();
            std::fs::create_dir_all(&root).unwrap();
            let directory = tempfile::tempdir_in(root).unwrap();
            let scope = Arc::new(KillScope::ProcessGroup {
                pid: AtomicI32::new(0),
                suppress: AtomicBool::new(suppress_kill),
                killed: tokio::sync::Notify::new(),
            });
            let settings = Settings {
                shell: "/bin/bash".into(),
                cargo_home: cargo_home(directory.path()),
                temporary_root: directory.path().into(),
                scope: scope.clone(),
                build: build(directory.path()),
                fail_stderr_notes: fail_notes,
            };
            let (mut host, guest) = tokio::io::duplex(1024);
            let agent = Task(tokio::spawn(serve(guest, NONCE.into(), settings)));
            assert_eq!(
                host_receive(&mut host).await.unwrap(),
                Some(Frame::Hello {
                    version: motor_winagent::MACOS_PROTOCOL_VERSION,
                    nonce: NONCE.into()
                })
            );
            host_send(
                &mut host,
                Frame::TreeEnd {
                    command: motor_winagent::Command {
                        command: command.into(),
                        cwd: directory
                            .path()
                            .canonicalize()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                        workspace: directory
                            .path()
                            .canonicalize()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                        env,
                        source_commit: String::new(),
                    },
                },
            )
            .await;
            Fixture {
                host,
                agent,
                scope,
                _directory: directory,
            }
        }

        async fn collect(fixture: &mut Fixture) -> (Vec<u8>, Vec<u8>, Frame) {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            loop {
                match host_receive(&mut fixture.host)
                    .await
                    .unwrap()
                    .expect("terminal frame")
                {
                    Frame::Output { stream, bytes } => match stream {
                        Stream::Stdout => stdout.extend(bytes),
                        Stream::Stderr => stderr.extend(bytes),
                    },
                    terminal @ (Frame::Exit { .. } | Frame::Signal { .. }) => {
                        assert!(host_receive(&mut fixture.host).await.unwrap().is_none());
                        (&mut fixture.agent.0).await.unwrap().unwrap();
                        return (stdout, stderr, terminal);
                    }
                    frame => panic!("unexpected frame {frame:?}"),
                }
            }
        }

        async fn wait_for_kill(fixture: &Fixture) {
            let KillScope::ProcessGroup { killed, .. } = &*fixture.scope else {
                unreachable!()
            };
            tokio::time::timeout(Duration::from_secs(3), killed.notified())
                .await
                .unwrap();
        }

        #[test]
        fn pinned_environment_overrides_caller_and_filters_secrets() {
            let mut caller = BTreeMap::new();
            for key in [
                "HOME",
                "TMPDIR",
                "PATH",
                "RUSTUP_HOME",
                "CARGO_HOME",
                "CARGO_TARGET_DIR",
            ] {
                caller.insert(key.to_owned(), "caller-value".to_owned());
            }
            caller.insert("RUST_BACKTRACE".into(), "1".into());
            caller.insert("CARGO_BUILD_JOBS".into(), "4".into());
            caller.insert("CARGO_REGISTRY_TOKEN".into(), "secret".into());
            caller.insert("BASH_ENV".into(), "host-script".into());
            let env = job_environment(&caller, Path::new("/fresh/job/tmp"), Path::new(CARGO_HOME));
            assert_eq!(env["HOME"], "/Users/motorjob");
            assert_eq!(env["TMPDIR"], "/fresh/job/tmp");
            assert_eq!(
                env["PATH"],
                "/opt/motor/cargo/bin:/opt/motor/bun/bin:/opt/motor/bin:/usr/bin:/bin:/usr/sbin:/sbin"
            );
            assert_eq!(env["RUSTUP_HOME"], "/opt/motor/rustup");
            assert_eq!(env["CARGO_HOME"], "/opt/motor/job/cargo-home");
            assert_eq!(env["RUST_BACKTRACE"], "1");
            assert_eq!(env["CARGO_BUILD_JOBS"], "4");
            // Pinned to the build volume's mount, never the caller's value.
            assert_eq!(env["CARGO_TARGET_DIR"], "/private/var/motor/build");
            for key in ["CARGO_REGISTRY_TOKEN", "BASH_ENV"] {
                assert!(!env.contains_key(key));
            }
        }

        #[test]
        fn source_commit_is_forced_and_only_binary_clean_values_pass_through() {
            let mut command = motor_winagent::Command {
                command: "true".into(),
                cwd: "/Users/test/repo".into(),
                workspace: "/Users/test/repo".into(),
                source_commit: "a".repeat(40),
                env: BTreeMap::from([
                    ("CK_REMOTE_SOURCE_COMMIT".into(), "spoofed".into()),
                    ("ck_remote_source_clean".into(), "1".into()),
                ]),
            };
            for (supplied, expected) in [("1", Some("1")), ("0", Some("0")), ("yes", None)] {
                command
                    .env
                    .insert("CK_REMOTE_SOURCE_CLEAN".into(), supplied.into());
                let env = command_environment(
                    &command,
                    Path::new("/fresh/job/tmp"),
                    Path::new(CARGO_HOME),
                )
                .unwrap();
                assert_eq!(env["CK_REMOTE_SOURCE_COMMIT"], command.source_commit);
                assert_eq!(
                    env.get("CK_REMOTE_SOURCE_CLEAN").map(String::as_str),
                    expected
                );
                assert!(!env.contains_key("ck_remote_source_clean"));
            }
            command.env.remove("CK_REMOTE_SOURCE_CLEAN");
            let env =
                command_environment(&command, Path::new("/fresh/job/tmp"), Path::new(CARGO_HOME))
                    .unwrap();
            assert!(!env.contains_key("CK_REMOTE_SOURCE_CLEAN"));
        }

        #[tokio::test]
        async fn job_command_pins_go_toolchain_cache_paths_and_guest_processors() {
            let mut fixture = launch_with(
                r#"printf '%s\n' "$GOTOOLCHAIN" "$GOPATH" "$GOCACHE" "$GOMODCACHE" "$GOMAXPROCS""#,
                false,
                false,
                [
                    "GOTOOLCHAIN",
                    "GOPATH",
                    "GOCACHE",
                    "GOMODCACHE",
                    "GOMAXPROCS",
                ]
                .into_iter()
                .map(|name| (name.into(), "caller-value".into()))
                .collect(),
                |_| None,
            )
            .await;
            assert_eq!(
                host_receive(&mut fixture.host).await.unwrap(),
                Some(Frame::Started {})
            );
            let (stdout, _, status) = collect(&mut fixture).await;
            assert_eq!(status, Frame::exit(0));
            let processors = std::thread::available_parallelism().unwrap().get();
            assert_eq!(
                String::from_utf8(stdout).unwrap(),
                format!(
                    "local\n/private/var/motor/build/.go\n/private/var/motor/build/.go/build\n/private/var/motor/build/.go/pkg/mod\n{processors}\n"
                )
            );
        }

        #[tokio::test]
        async fn job_command_uses_only_a_real_go_proxy_directory_and_default_sum_verification() {
            use std::{fs, os::unix::fs::symlink};

            for kind in ["directory", "absent", "link", "file"] {
                let mut fixture = launch_with_cargo_home(
                    r#"printf '%s\n' "$GOPROXY" "${GOSUMDB-unset}" "${GONOSUMDB-unset}" "${GOPRIVATE-unset}" "${GOAUTH-unset}""#,
                    false,
                    false,
                    ["GOPROXY", "GOSUMDB", "GONOSUMDB", "GOPRIVATE", "GOAUTH"]
                        .into_iter()
                        .map(|name| (name.into(), "caller-value".into()))
                        .collect(),
                    |_| None,
                    |root| {
                        let cargo_home = root.join("cargo-home");
                        fs::create_dir(&cargo_home).unwrap();
                        let proxy = cargo_home.join("go-proxy");
                        match kind {
                            "directory" => fs::create_dir(proxy).unwrap(),
                            "link" => symlink(root, proxy).unwrap(),
                            "file" => fs::write(proxy, b"not a directory").unwrap(),
                            "absent" => {}
                            _ => unreachable!(),
                        }
                        cargo_home
                    },
                )
                .await;
                assert_eq!(
                    host_receive(&mut fixture.host).await.unwrap(),
                    Some(Frame::Started {})
                );
                let (stdout, stderr, status) = collect(&mut fixture).await;
                let expected = if kind == "directory" {
                    "file:///opt/motor/job/cargo-home/go-proxy"
                } else {
                    "off"
                };
                assert_eq!(
                    stdout,
                    format!("{expected}\nunset\nunset\nunset\nunset\n").as_bytes()
                );
                assert!(stderr.is_empty());
                assert_eq!(status, Frame::exit(0));
            }
        }

        #[tokio::test]
        async fn exit_7_is_exit_not_signal() {
            let mut fixture = start("exit 7", false).await;
            assert_eq!(collect(&mut fixture).await.2, Frame::exit(7));
        }

        #[tokio::test]
        async fn a_requested_pipeline_report_rides_in_the_exit_frame() {
            for (command, request, pipestatus) in [
                ("false | cat", "1", Some(vec![1, 0])),
                ("(exit 4) | (exit 5) | cat", "1", Some(vec![4, 5, 0])),
                ("false | cat; echo hi", "1", None),
                ("trap 'true' EXIT; false | cat", "1", None),
                ("false | cat; exec true", "1", None),
                // Only the exact value asks; an older runner sends none at all.
                ("false | cat", "yes", None),
            ] {
                let mut fixture = start_recorded(command, request).await;
                assert_eq!(
                    collect(&mut fixture).await.2,
                    Frame::Exit {
                        code: 0,
                        pipestatus
                    },
                    "{command}"
                );
                // The files are gone with the session.
                assert_eq!(
                    std::fs::read_dir(fixture._directory.path())
                        .unwrap()
                        .count(),
                    0
                );
            }
            let mut fixture = start("false | cat", false).await;
            assert_eq!(collect(&mut fixture).await.2, Frame::exit(0));
        }

        #[tokio::test]
        async fn recording_changes_neither_output_nor_environment_nor_a_crash() {
            let probe = "echo \"[${BASH_ENV-unset}] [${MOTOR_PIPESTATUS-unset}]\" | cat; \
                         env | grep -c -e BASH_ENV -e MOTOR_PIPESTATUS";
            let mut fixture = start_recorded(probe, "1").await;
            let (stdout, stderr, terminal) = collect(&mut fixture).await;
            assert_eq!(String::from_utf8(stdout).unwrap(), "[unset] [unset]\n0\n");
            assert_eq!(stderr, b"");
            // grep's own status; it selected no line.
            assert_eq!(
                terminal,
                Frame::Exit {
                    code: 1,
                    pipestatus: Some(vec![0, 1])
                }
            );
            // Without a pipe the shell gets no trap, so it still replaces itself.
            let mut fixture = start_recorded("sh -c 'ulimit -c 0; kill -SEGV $$'", "1").await;
            assert_eq!(collect(&mut fixture).await.2, Frame::Signal { signal: 11 });
        }

        #[test]
        fn only_the_record_is_writable_and_a_replaced_record_is_not_followed() {
            use std::os::unix::fs::PermissionsExt;
            let root = cortexkit_test_support::scratch_root();
            std::fs::create_dir_all(&root).unwrap();
            let root = tempfile::tempdir_in(root).unwrap();
            let recording = Recording::new(root.path(), None).unwrap();
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            let directory = recording.directory.path();
            let record = directory.join(motor_winagent::pipestatus::RECORD_FILE);
            assert_eq!(mode(directory), 0o755);
            assert_eq!(mode(&recording.recorder()), 0o444);
            assert_eq!(mode(&record), 0o600);
            assert_eq!(recording.read().unwrap(), None);
            std::fs::write(&record, "1 0\n").unwrap();
            assert_eq!(recording.read().unwrap(), Some(vec![1, 0]));
            let elsewhere = root.path().join("elsewhere");
            std::fs::rename(&record, &elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &record).unwrap();
            assert!(recording.read().is_err());
        }

        #[tokio::test]
        async fn segv_is_signal_11_not_exit_139() {
            let mut fixture = start("ulimit -c 0; kill -SEGV $$", false).await;
            assert_eq!(collect(&mut fixture).await.2, Frame::Signal { signal: 11 });
        }

        #[tokio::test]
        async fn background_writer_is_killed_before_exit_0_within_two_seconds() {
            let mut fixture = start("sleep 1000 & exit 0", false).await;
            let result = tokio::time::timeout(Duration::from_secs(2), collect(&mut fixture))
                .await
                .unwrap();
            assert_eq!(result.2, Frame::exit(0));
        }

        #[tokio::test]
        async fn background_writer_is_killed_before_signal_11_within_two_seconds() {
            let mut fixture = start("ulimit -c 0; sleep 1000 & kill -SEGV $$", false).await;
            let result = tokio::time::timeout(Duration::from_secs(2), collect(&mut fixture))
                .await
                .unwrap();
            assert_eq!(result.2, Frame::Signal { signal: 11 });
        }

        #[tokio::test]
        async fn delayed_reader_gets_all_output_before_status_without_forwarding_deadline() {
            let mut fixture = start("head -c 2097152 /dev/zero; printf 'tail-out\\377\\200'; head -c 2097153 /dev/zero >&2; printf 'tail-err\\377\\200' >&2", false).await;
            wait_for_kill(&fixture).await;
            tokio::time::sleep(Duration::from_millis(2500)).await;
            let (stdout, stderr, terminal) = collect(&mut fixture).await;
            let mut expected_out = vec![0; 2097152];
            expected_out.extend(b"tail-out\xff\x80");
            let mut expected_err = vec![0; 2097153];
            expected_err.extend(b"tail-err\xff\x80");
            assert_eq!(stdout, expected_out);
            assert_eq!(stderr, expected_err);
            assert_eq!(terminal, Frame::exit(0));
        }

        #[tokio::test]
        async fn pipe_not_eof_after_kill_closes_session_without_terminal() {
            // Simulate an inherited writer surviving the uid kill. The fixture
            // owns and kills this process group after checking the failure path.
            let mut fixture = start("sleep 1000 & exit 0", true).await;
            let began = tokio::time::Instant::now();
            let session =
                tokio::time::timeout(Duration::from_secs(3), collect_session(&mut fixture))
                    .await
                    .unwrap();
            assert!(session.release.is_none());
            assert!(session.terminal.is_none());
            assert_eq!(
                session.stderr,
                b"motor: output_incomplete: pipe did not reach EOF after SIGKILL\n"
            );
            let error = (&mut fixture.agent.0).await.unwrap().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(error.to_string().contains("output_incomplete"));
            assert!(began.elapsed() >= Duration::from_secs(2));
        }

        #[tokio::test]
        async fn unexpected_host_frame_during_command_reports_reason_before_close() {
            let mut fixture = start("printf job-err >&2; exec sleep 30", false).await;
            assert_eq!(
                host_receive(&mut fixture.host).await.unwrap(),
                Some(Frame::Output {
                    stream: Stream::Stderr,
                    bytes: b"job-err".to_vec(),
                })
            );
            host_send(&mut fixture.host, Frame::Started {}).await;
            let session =
                tokio::time::timeout(Duration::from_secs(2), collect_session(&mut fixture))
                    .await
                    .unwrap();
            assert_eq!(session.stderr, b"\nmotor: unexpected host frame\n");
            assert!(session.release.is_none());
            assert!(session.terminal.is_none());
            assert_eq!(
                (&mut fixture.agent.0)
                    .await
                    .unwrap()
                    .unwrap_err()
                    .to_string(),
                "unexpected host frame"
            );
        }

        #[tokio::test]
        async fn cancel_kills_shell_and_background_processes() {
            let mut fixture = start("sleep 1000 & wait", false).await;
            host_send(&mut fixture.host, Frame::Cancel {}).await;
            wait_for_kill(&fixture).await;
            let result = tokio::time::timeout(Duration::from_secs(2), collect(&mut fixture))
                .await
                .unwrap();
            assert_eq!(result.2, Frame::Signal { signal: 9 });
        }

        #[tokio::test]
        async fn cancel_is_processed_while_host_output_is_blocked() {
            let mut fixture = start("head -c 2097152 /dev/zero; sleep 1000 & wait", false).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            host_send(&mut fixture.host, Frame::Cancel {}).await;
            wait_for_kill(&fixture).await;
            let result = tokio::time::timeout(Duration::from_secs(2), collect(&mut fixture))
                .await
                .unwrap();
            assert_eq!(result.2, Frame::Signal { signal: 9 });
        }

        #[tokio::test]
        async fn bash_uses_caller_cwd_and_fresh_tmpdir() {
            let mut first = start("printf '%s\\n' \"$PWD\" \"$HOME\" \"$TMPDIR\"; test -d \"$TMPDIR\" && test -w \"$TMPDIR\"", false).await;
            let (stdout, _, status) = collect(&mut first).await;
            assert_eq!(status, Frame::exit(0));
            let text = String::from_utf8(stdout).unwrap();
            let lines: Vec<_> = text.lines().collect();
            assert_eq!(
                lines[0],
                first
                    ._directory
                    .path()
                    .canonicalize()
                    .unwrap()
                    .to_str()
                    .unwrap()
            );
            assert_eq!(lines[1], HOME);
            let first_tmp = lines[2].to_owned();
            assert!(!Path::new(&first_tmp).exists());
            let mut second = start("printf '%s' \"$TMPDIR\"", false).await;
            let (stdout, _, _) = collect(&mut second).await;
            assert_ne!(String::from_utf8(stdout).unwrap(), first_tmp);
        }

        /// Stands in for the build disk and records what the agent asked of it.
        struct FakeVolume {
            directory: PathBuf,
            events: Arc<Mutex<Vec<&'static str>>>,
            options: FakeOptions,
        }
        #[derive(Default)]
        struct FakeOptions {
            notice: Option<String>,
            fail_attach: bool,
            fail_detach: bool,
            bad_root: bool,
            /// Whether a release failure has no diagnostic to append.
            quiet: bool,
            watch_fault: bool,
            guard_lines: Vec<String>,
            unmount_log: Option<tokio::sync::oneshot::Receiver<io::Result<String>>>,
            /// Whether the agent's own stderr appends fail.
            fail_notes: bool,
            /// Whether the job's processes survive the kill sweep.
            suppress_kill: bool,
        }
        impl FakeVolume {
            fn detach_failure(
                &self,
                phase: &'static str,
                detail: &str,
                error: io::Error,
            ) -> crate::build_volume::DetachFailure {
                let diagnostic = (!self.options.quiet).then(|| {
                    self.events.lock().unwrap().push(phase);
                    format!(
                        "motor: build-volume diagnostic {phase}: {detail} getfsstat=[mount table]\n"
                    )
                });
                crate::build_volume::DetachFailure { error, diagnostic }
            }
        }
        impl crate::build_volume::BuildVolume for FakeVolume {
            fn attach(&mut self) -> io::Result<Option<String>> {
                self.events.lock().unwrap().push("attach");
                if self.options.fail_attach {
                    return Err(io::Error::other("no build disk"));
                }
                std::fs::write(self.directory.join("mounted"), "").unwrap();
                Ok(self.options.notice.clone())
            }
            fn detach(
                &mut self,
                no_job_processes: &dyn Fn() -> io::Result<()>,
            ) -> Result<(), crate::build_volume::DetachFailure> {
                // A slow unmount: the exit must still wait for it.
                std::thread::sleep(Duration::from_millis(300));
                self.events.lock().unwrap().push("detach");
                if self.options.bad_root {
                    return Err(self.detach_failure(
                        "before-detach",
                        "statfs_error=missing mount",
                        io::Error::other("missing mount"),
                    ));
                }
                if self.options.fail_detach {
                    return Err(self.detach_failure(
                        "detach-failed",
                        "metadata",
                        io::Error::other("volume busy"),
                    ));
                }
                no_job_processes()
                    .map_err(|error| self.detach_failure("detach-failed", "metadata", error))
            }
            fn command_started(&mut self) {
                self.events.lock().unwrap().push("command-started");
            }
            fn watch_report(&mut self) -> Option<String> {
                self.events.lock().unwrap().push("watch-report");
                self.options.watch_fault.then(|| {
                    "motor: build-volume diagnostic watch: target stopped naming the build volume root; getfsstat=[mount table]\n".to_owned()
                })
            }
            fn take_unmount_log(&mut self) -> Option<crate::build_volume::unmount_log::Query> {
                let report = self.options.unmount_log.take()?;
                Some(tokio::spawn(async move {
                    report.await.map_err(io::Error::other)?
                }))
            }
            fn take_guard_lines(&mut self) -> Vec<String> {
                std::mem::take(&mut self.options.guard_lines)
            }
        }
        async fn launch_with_volume(
            command: &str,
            notice: Option<&str>,
            fail_attach: bool,
            fail_detach: bool,
        ) -> (Fixture, Arc<Mutex<Vec<&'static str>>>) {
            launch_fake(
                command,
                FakeOptions {
                    notice: notice.map(str::to_owned),
                    fail_attach,
                    fail_detach,
                    ..FakeOptions::default()
                },
            )
            .await
        }
        async fn launch_fake(
            command: &str,
            options: FakeOptions,
        ) -> (Fixture, Arc<Mutex<Vec<&'static str>>>) {
            let events = Arc::new(Mutex::new(Vec::new()));
            let recorded = events.clone();
            let (suppress, fail_notes) = (options.suppress_kill, options.fail_notes);
            let fixture = launch_full(command, suppress, fail_notes, move |directory| {
                Some(Box::new(FakeVolume {
                    directory: directory.into(),
                    events: recorded,
                    options,
                })
                    as Box<dyn crate::build_volume::BuildVolume>)
            })
            .await;
            (fixture, events)
        }
        /// What one session sent after Started.
        struct Seen {
            stdout: Vec<u8>,
            stderr: Vec<u8>,
            release: Option<Frame>,
            terminal: Option<Frame>,
        }
        /// Reads frames until the session ends.
        async fn collect_session(fixture: &mut Fixture) -> Seen {
            let mut session = Seen {
                stdout: Vec::new(),
                stderr: Vec::new(),
                release: None,
                terminal: None,
            };
            loop {
                match host_receive(&mut fixture.host).await.unwrap() {
                    Some(Frame::Started {}) => {}
                    Some(Frame::Output {
                        stream: Stream::Stdout,
                        bytes,
                    }) => session.stdout.extend(bytes),
                    Some(Frame::Output {
                        stream: Stream::Stderr,
                        bytes,
                    }) => session.stderr.extend(bytes),
                    Some(frame @ Frame::BuildRelease { .. }) => {
                        assert!(session.release.is_none() && session.terminal.is_none());
                        session.release = Some(frame);
                    }
                    Some(frame @ (Frame::Exit { .. } | Frame::Signal { .. })) => {
                        assert!(
                            session.terminal.is_none(),
                            "second terminal frame {frame:?}"
                        );
                        session.terminal = Some(frame);
                    }
                    None => break,
                    Some(frame) => panic!("unexpected frame {frame:?}"),
                }
            }
            session
        }
        fn released() -> Option<Frame> {
            Some(Frame::BuildRelease {
                released: true,
                reason: String::new(),
            })
        }
        fn not_released(reason: &str) -> Option<Frame> {
            Some(Frame::BuildRelease {
                released: false,
                reason: reason.into(),
            })
        }

        #[tokio::test]
        async fn build_volume_is_attached_before_the_command_and_detached_before_its_exit() {
            let (mut fixture, events) = launch_with_volume(
                "test -f mounted && echo ran",
                Some("motor: cold\n"),
                false,
                false,
            )
            .await;
            assert_eq!(
                host_receive(&mut fixture.host).await.unwrap(),
                Some(Frame::Started {})
            );
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let release = loop {
                match host_receive(&mut fixture.host).await.unwrap().unwrap() {
                    Frame::Output {
                        stream: Stream::Stdout,
                        bytes,
                    } => stdout.extend(bytes),
                    Frame::Output {
                        stream: Stream::Stderr,
                        bytes,
                    } => stderr.extend(bytes),
                    release => break release,
                }
            };
            // Checked when the release report arrives, not after the agent ends.
            assert_eq!(
                *events.lock().unwrap(),
                ["attach", "command-started", "watch-report", "detach"]
            );
            assert_eq!(Some(release), released());
            assert_eq!(
                host_receive(&mut fixture.host).await.unwrap(),
                Some(Frame::exit(0))
            );
            assert_eq!(stdout, b"ran\n");
            assert_eq!(stderr, b"motor: cold\n");
            (&mut fixture.agent.0).await.unwrap().unwrap();
        }

        #[tokio::test]
        async fn failed_build_volume_attach_runs_no_command_and_says_why() {
            let (mut fixture, events) = launch_with_volume("touch ran", None, true, false).await;
            // The reason travels as the one stderr line the protocol allows
            // after Started; no Exit follows.
            assert_eq!(
                host_receive(&mut fixture.host).await.unwrap(),
                Some(Frame::Started {})
            );
            assert_eq!(
                host_receive(&mut fixture.host).await.unwrap(),
                Some(Frame::Output {
                    stream: Stream::Stderr,
                    bytes: b"motor: the build disk could not be mounted: no build disk\n".to_vec(),
                })
            );
            assert!(host_receive(&mut fixture.host).await.unwrap().is_none());
            assert!((&mut fixture.agent.0).await.unwrap().is_err());
            assert_eq!(*events.lock().unwrap(), ["attach"]);
            assert!(!fixture._directory.path().join("ran").exists());
        }

        /// A failed release is reported as `BuildRelease { released: false }`
        /// with its reason, then the command's real exit; the caller also
        /// gets the reason as the last line of standard error.
        #[tokio::test]
        async fn failed_build_volume_detach_says_why_and_still_reports_the_exit() {
            let (mut fixture, events) =
                launch_with_volume("echo ran; printf job-err >&2; exit 3", None, false, true).await;
            let session = collect_session(&mut fixture).await;
            assert_eq!(session.release, not_released("volume busy"));
            assert_eq!(session.terminal, Some(Frame::exit(3)));
            assert!((&mut fixture.agent.0).await.unwrap().is_err());
            assert_eq!(
                *events.lock().unwrap(),
                [
                    "attach",
                    "command-started",
                    "watch-report",
                    "detach",
                    "detach-failed"
                ]
            );
            assert_eq!(session.stdout, b"ran\n");
            // The reason is the last line, after all of the command's output.
            assert_eq!(
                String::from_utf8(session.stderr).unwrap(),
                "job-err\nmotor: build-volume diagnostic detach-failed: metadata getfsstat=[mount table]\nmotor: the build disk could not be released: volume busy\n"
            );
        }

        /// Without diagnostics in between, the reason still starts a line of
        /// its own after a command that left stderr without a newline.
        #[tokio::test]
        async fn release_failure_line_starts_its_own_line_after_unterminated_stderr() {
            let (mut fixture, _) = launch_fake(
                "printf job-err >&2; exit 4",
                FakeOptions {
                    fail_detach: true,
                    quiet: true,
                    ..FakeOptions::default()
                },
            )
            .await;
            let session = collect_session(&mut fixture).await;
            assert_eq!(session.terminal, Some(Frame::exit(4)));
            assert_eq!(
                String::from_utf8(session.stderr).unwrap(),
                "job-err\nmotor: the build disk could not be released: volume busy\n"
            );
        }

        /// The release report and the command's status come from memory: when
        /// the agent cannot write its own lines to the job's standard error
        /// (a full /var/tmp), the real Exit or Signal still arrives, after a
        /// release report that says whether the disk was released.
        #[tokio::test]
        async fn real_outcome_and_release_survive_failed_stderr_appends() {
            for (command, terminal) in [
                ("exit 7", Frame::exit(7)),
                ("ulimit -c 0; kill -SEGV $$", Frame::Signal { signal: 11 }),
            ] {
                for fail_detach in [false, true] {
                    let (mut fixture, _) = launch_fake(
                        command,
                        FakeOptions {
                            notice: Some("motor: cold\n".into()),
                            fail_detach,
                            watch_fault: true,
                            fail_notes: true,
                            ..FakeOptions::default()
                        },
                    )
                    .await;
                    let session = collect_session(&mut fixture).await;
                    assert_eq!(session.terminal, Some(terminal.clone()), "{command}");
                    let expected = if fail_detach {
                        not_released("volume busy")
                    } else {
                        released()
                    };
                    assert_eq!(session.release, expected, "{command} {fail_detach}");
                    // Only the notice written before the command reached the
                    // job's standard error; none of the agent's later lines.
                    assert_eq!(String::from_utf8(session.stderr).unwrap(), "motor: cold\n");
                }
            }
        }

        /// A survivor that closed its output pipes must not enter detach or
        /// hide the command's exit status.
        #[tokio::test]
        async fn failed_post_exit_sweep_reports_failed_release_then_exit() {
            let (mut fixture, events) = launch_fake(
                "(sleep 30 </dev/null >/dev/null 2>&1 &); exit 7",
                FakeOptions {
                    suppress_kill: true,
                    quiet: true,
                    ..FakeOptions::default()
                },
            )
            .await;
            let session = collect_session(&mut fixture).await;
            assert_eq!(
                session.release,
                not_released("job processes were running after the job ended")
            );
            assert_eq!(session.terminal, Some(Frame::exit(7)));
            assert_eq!(
                *events.lock().unwrap(),
                ["attach", "command-started", "watch-report"]
            );
        }

        #[tokio::test]
        async fn failed_post_exit_sweep_without_volume_reports_reason_and_exit() {
            let mut fixture = start(
                "printf job-err >&2; (sleep 30 </dev/null >/dev/null 2>&1 &); exit 7",
                true,
            )
            .await;
            let session = collect_session(&mut fixture).await;
            assert!(session.release.is_none());
            assert_eq!(session.terminal, Some(Frame::exit(7)));
            assert_eq!(
                session.stderr,
                b"job-err\nmotor: job processes were running after the job ended\n"
            );
        }

        /// The watch is told when the command starts, and its fault report
        /// comes before successful release.
        #[tokio::test]
        async fn watch_report_comes_once_before_release() {
            let (mut fixture, events) = launch_fake(
                "printf job-err >&2",
                FakeOptions {
                    watch_fault: true,
                    ..FakeOptions::default()
                },
            )
            .await;
            let session = collect_session(&mut fixture).await;
            assert_eq!(session.release, released());
            assert_eq!(session.terminal, Some(Frame::exit(0)));
            assert_eq!(
                *events.lock().unwrap(),
                ["attach", "command-started", "watch-report", "detach"]
            );
            assert_eq!(
                String::from_utf8(session.stderr).unwrap(),
                "job-err\nmotor: build-volume diagnostic watch: target stopped naming the build volume root; getfsstat=[mount table]\n"
            );
        }

        mod guard_output {
            use super::*;

            #[tokio::test]
            async fn guard_refusals_are_appended_to_job_stderr() {
                let refusals = [
                    "motor: build-volume diagnostic guard: refused a disk-service unmount request at 5 ms since mount\n",
                    "motor: build-volume diagnostic guard: refused a disk-service eject request at 10 ms since mount\n",
                ];
                let (mut fixture, _) = launch_fake(
                    "printf job-err >&2",
                    FakeOptions {
                        guard_lines: refusals.map(str::to_owned).to_vec(),
                        ..FakeOptions::default()
                    },
                )
                .await;
                let session = collect_session(&mut fixture).await;
                assert_eq!(
                    session.stderr,
                    format!("job-err\n{}", refusals.concat()).as_bytes()
                );
                assert_eq!(session.release, released());
                assert_eq!(session.terminal, Some(Frame::exit(0)));
            }
        }

        #[tokio::test]
        async fn pending_unmount_log_waits_for_output_without_holding_existing_diagnostics() {
            let (complete, pending) = tokio::sync::oneshot::channel();
            let (mut fixture, _) = launch_fake(
                "printf job-err >&2; exit 5",
                FakeOptions {
                    bad_root: true,
                    watch_fault: true,
                    unmount_log: Some(pending),
                    ..FakeOptions::default()
                },
            )
            .await;
            let existing = concat!(
                "job-err\n",
                "motor: build-volume diagnostic watch: target stopped naming the build volume root; getfsstat=[mount table]\n",
                "motor: build-volume diagnostic before-detach: statfs_error=missing mount getfsstat=[mount table]\n",
                "motor: the build disk could not be released: missing mount\n"
            );
            let mut stderr = Vec::new();
            while stderr.len() < existing.len() {
                match tokio::time::timeout(Duration::from_secs(10), host_receive(&mut fixture.host))
                    .await
                    .expect("existing diagnostics must not wait for the query")
                    .unwrap()
                {
                    Some(Frame::Started {}) => {}
                    Some(Frame::Output {
                        stream: Stream::Stderr,
                        bytes,
                    }) => stderr.extend(bytes),
                    frame => {
                        panic!("expected existing stderr before the terminal frames: {frame:?}")
                    }
                }
            }
            assert_eq!(stderr, existing.as_bytes());

            let lines = concat!(
                "motor: build-volume unmount log: disk8s1 unmounting volume MotorBuild\n",
                "motor: build-volume unmount log: diskarbitrationd finished\n",
            );
            let _ = complete.send(Ok(lines.into()));
            assert_eq!(
                host_receive(&mut fixture.host).await.unwrap(),
                Some(Frame::Output {
                    stream: Stream::Stderr,
                    bytes: lines.as_bytes().to_vec(),
                })
            );
            let session = collect_session(&mut fixture).await;
            assert_eq!(session.release, not_released("missing mount"));
            assert_eq!(session.terminal, Some(Frame::exit(5)));
            assert!(session.stderr.is_empty());
        }

        #[tokio::test]
        async fn healthy_build_volume_emits_no_diagnostics() {
            let (mut fixture, _) = launch_with_volume(":", None, false, false).await;
            let session = collect_session(&mut fixture).await;
            assert_eq!(session.release, released());
            assert_eq!(session.terminal, Some(Frame::exit(0)));
            assert!(session.stderr.is_empty());
        }

        #[tokio::test]
        async fn bad_root_at_detach_reports_once_apart_from_the_watch() {
            let (mut fixture, _) = launch_fake(
                "exit 5",
                FakeOptions {
                    bad_root: true,
                    watch_fault: true,
                    ..FakeOptions::default()
                },
            )
            .await;
            let session = collect_session(&mut fixture).await;
            assert_eq!(session.release, not_released("missing mount"));
            assert_eq!(session.terminal, Some(Frame::exit(5)));
            assert!((&mut fixture.agent.0).await.unwrap().is_err());
            assert_eq!(
                String::from_utf8(session.stderr).unwrap(),
                concat!(
                    "motor: build-volume diagnostic watch: target stopped naming the build volume root; getfsstat=[mount table]\n",
                    "motor: build-volume diagnostic before-detach: statfs_error=missing mount getfsstat=[mount table]\n",
                    "motor: the build disk could not be released: missing mount\n",
                )
            );
        }

        #[test]
        fn release_reason_is_one_line_within_the_frame_bound() {
            let reason = short_reason(&io::Error::other(format!("a\n b {}", "é".repeat(2000))));
            assert!(reason.starts_with("a b é"));
            assert!(reason.len() <= motor_winagent::MAX_RELEASE_REASON_BYTES);
            assert!(reason.len() > motor_winagent::MAX_RELEASE_REASON_BYTES - 2);
        }

        #[test]
        fn build_disk_failure_is_one_line() {
            let error = io::Error::other("diskutil failed:\n  Error: busy\n");
            assert_eq!(
                build_disk_failure("released", &error),
                "motor: the build disk could not be released: diskutil failed: Error: busy\n"
            );
            // A long reason is cut short, so the line's start stays within
            // the stderr tail the host keeps (4096 bytes).
            let long = build_disk_failure("released", &io::Error::other("x".repeat(10_000)));
            assert!(long.starts_with("motor: the build disk could not be released: xxx"));
            assert!(long.ends_with(" [truncated]\n"));
            assert!(long.len() < 1200, "{}", long.len());
        }
    }
}

#[cfg(unix)]
pub use execution::{job_environment, serve_guest};
