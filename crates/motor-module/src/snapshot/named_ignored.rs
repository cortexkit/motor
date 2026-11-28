use super::{command, head_gitlinks, output, output_bytes, runner_owned, Index};
use cortexkit_exec_remote_types::{IGNORED_FILES_MAX_BYTES, IGNORED_FILES_MAX_COUNT};
use cortexkit_worktree_include::is_credential_name;
use std::{
    collections::BTreeSet,
    ffi::{CStr, CString, OsStr},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt, fs::PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
};

pub(crate) struct NamedFile<'a> {
    name: &'a str,
    bytes: Vec<u8>,
    executable: bool,
}

pub(crate) fn read<'a>(checkout: &Path, names: &'a [String]) -> Result<Vec<NamedFile<'a>>, String> {
    let Some(first) = names.first() else {
        return Ok(Vec::new());
    };
    let checkout = fs::canonicalize(checkout)
        .map_err(|_| reject(first, "cannot resolve the checkout root"))?;
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&checkout)
        .map_err(|_| reject(first, "cannot open the checkout root"))?;
    let index = output_bytes(command(&checkout).args([
        "-c",
        "core.fsmonitor=false",
        "ls-files",
        "--stage",
        "-z",
    ]))
    .map_err(|_| reject(first, "cannot verify which paths Git tracks"))?;
    let mut tracked = BTreeSet::new();
    let mut gitlinks = head_gitlinks(&checkout, "HEAD")
        .map_err(|_| reject(first, "cannot verify which paths are submodules"))?;
    for entry in nul_fields(&index) {
        if let Some(tab) = entry.iter().position(|&byte| byte == b'\t') {
            let name = &entry[tab + 1..];
            tracked.insert(name);
            if entry.starts_with(b"160000 ") {
                gitlinks.insert(OsStr::from_bytes(name).into());
            }
        }
    }

    let mut candidates = Vec::new();
    let mut seen = BTreeSet::new();
    let mut later_rejection = None;
    // Batch Git's ignore check for the eligible prefix, then consider every
    // rule in request order so an earlier invalid file wins over a later one.
    for (i, name) in names.iter().enumerate() {
        let candidate = if i >= IGNORED_FILES_MAX_COUNT {
            Err("the run exceeds 64 named files")
        } else if !seen.insert(name) {
            // Repeated entries count towards the request limit but share one read.
            continue;
        } else {
            open_named(&root, name, &tracked, &gitlinks)
        };
        match candidate {
            Ok((file, executable)) => candidates.push((name.as_str(), file, executable)),
            Err(rule) => {
                later_rejection = Some(reject(name, rule));
                break;
            }
        }
    }
    if candidates.is_empty() {
        return later_rejection.map_or_else(|| Ok(Vec::new()), Err);
    }

    let mut query = Vec::new();
    for (name, _, _) in &candidates {
        // Make a leading colon literal rather than Git pathspec magic.
        query.extend_from_slice(b"./");
        query.extend_from_slice(name.as_bytes());
        query.push(0);
    }
    let ignored = git_input(
        command(&checkout).args([
            "-c",
            "core.fsmonitor=false",
            "check-ignore",
            "--stdin",
            "-z",
        ]),
        &query,
    )
    .ok()
    .filter(|result| matches!(result.status.code(), Some(0 | 1)))
    .ok_or_else(|| reject(first, "cannot verify whether Git ignores the path"))?;
    let ignored: BTreeSet<_> = nul_fields(&ignored.stdout)
        .filter_map(|path| path.strip_prefix(b"./"))
        .collect();

    let mut remaining = IGNORED_FILES_MAX_BYTES;
    let mut files = Vec::new();
    for (name, file, executable) in candidates {
        if !ignored.contains(name.as_bytes()) {
            return Err(reject(name, "Git does not ignore the path"));
        }
        let mut bytes = Vec::new();
        file.take(remaining + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| reject(name, "cannot read the opened file"))?;
        remaining = remaining
            .checked_sub(bytes.len() as u64)
            .ok_or_else(|| reject(name, "the run exceeds 16 MiB of named files"))?;
        files.push(NamedFile {
            name,
            bytes,
            executable,
        });
    }
    later_rejection.map_or(Ok(files), Err)
}

fn reject(path: &str, rule: &str) -> String {
    format!("{path:?}: {rule}")
}

fn nul_fields(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.split(|&byte| byte == 0)
        .filter(|field| !field.is_empty())
}

fn open_named(
    root: &File,
    name: &str,
    tracked: &BTreeSet<&[u8]>,
    gitlinks: &BTreeSet<PathBuf>,
) -> Result<(File, bool), &'static str> {
    let mut parts = name.split('/').peekable();
    if name.starts_with('/')
        || name.contains(['\\', '\0'])
        || matches!(name.as_bytes(), [b'A'..=b'Z' | b'a'..=b'z', b':', ..])
        || parts.clone().any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("expected a relative forward-slash path with no empty, '.' or '..' components");
    }
    // Runners that predate literal ignore checks read a leading colon as pathspec magic.
    if name.starts_with(':') {
        return Err("leading ':' is Git pathspec syntax on older runners");
    }
    if runner_owned(name.as_bytes()) {
        return Err("the root target directory belongs to the runner");
    }
    if parts.clone().any(|part| part.eq_ignore_ascii_case(".git")) {
        return Err("Git metadata components are excluded");
    }
    if is_credential_name(parts.clone().next_back().unwrap()) {
        return Err("credential-looking file names are not allowed");
    }
    if tracked.contains(name.as_bytes()) {
        return Err("the path is tracked by Git");
    }
    if Path::new(name)
        .ancestors()
        .any(|ancestor| gitlinks.contains(ancestor))
    {
        return Err("the path is inside a submodule");
    }

    // Open each component relative to the directory already checked so a
    // concurrent rename cannot make a later open follow a symlink.
    let mut opened = None;
    while let Some(part) = parts.next() {
        let dir = opened.as_ref().unwrap_or(root);
        let part = CString::new(part).expect("path components were checked for NUL");
        if parts.peek().is_some() {
            let next = open_at(dir, &part, libc::O_DIRECTORY)
                .map_err(|_| "directory components must exist and must not be symlinks")?;
            match stat_at(&next, c".git") {
                Ok(_) => return Err("the path is inside a nested checkout"),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err("cannot check the directory for a nested checkout"),
            }
            opened = Some(next);
        } else {
            let regular = "the path must be a regular file, not a symlink";
            if stat_at(dir, &part)
                .map_err(|_| "cannot inspect the file")?
                .st_mode
                & libc::S_IFMT
                != libc::S_IFREG
            {
                return Err(regular);
            }
            // Nonblocking also avoids waiting if a FIFO replaces the file
            // between the metadata check and open.
            let file = open_at(dir, &part, libc::O_NONBLOCK)
                .map_err(|_| "cannot open the file without following symlinks")?;
            let metadata = file
                .metadata()
                .map_err(|_| "cannot inspect the opened file")?;
            if !metadata.is_file() {
                return Err(regular);
            }
            return Ok((file, metadata.permissions().mode() & 0o100 != 0));
        }
    }
    unreachable!("a validated path has at least one component")
}

fn open_at(dir: &File, part: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: dir remains open, part is NUL-terminated, and O_CREAT is not set.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            part.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | flags,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor that File now owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn stat_at(dir: &File, part: &CStr) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::uninit();
    // SAFETY: dir and part are live and stat points to storage of the correct size.
    let status = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            part.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatat initialized stat on success.
    Ok(unsafe { stat.assume_init() })
}

fn git_input(cmd: &mut Command, input: &[u8]) -> io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("Git stdin was piped");
    thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let result = child.wait_with_output()?;
        let written = writer.join().expect("Git input writer panicked");
        if result.status.success() {
            written?;
        }
        Ok(result)
    })
}

pub(super) fn write_blobs(root: &Path, files: &[NamedFile<'_>]) -> io::Result<Vec<String>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let filemode = command(root)
        .args(["config", "--type=bool", "--get", "core.filemode"])
        .output()?;
    let trust_exec = match filemode.status.code() {
        Some(0) => filemode.stdout == b"true\n",
        Some(1) => true,
        _ => return Err(io::Error::other("cannot read Git's core.filemode")),
    };
    files
        .iter()
        .map(|file| {
            let result = git_input(
                command(root).args(["hash-object", "-w", "--stdin"]),
                &file.bytes,
            )?;
            if !result.status.success() {
                return Err(io::Error::other(
                    String::from_utf8_lossy(&result.stderr).into_owned(),
                ));
            }
            let oid = std::str::from_utf8(&result.stdout)
                .map_err(io::Error::other)?
                .trim();
            let mode = if trust_exec && file.executable {
                "100755"
            } else {
                "100644"
            };
            Ok(format!("{mode},{oid},{}", file.name))
        })
        .collect()
}

pub(super) fn add_to_index(root: &Path, index: &Index, entries: &[String]) -> io::Result<()> {
    for entry in entries {
        output(command(root).env("GIT_INDEX_FILE", &index.0).args([
            "update-index",
            "--add",
            "--cacheinfo",
            entry,
        ]))?;
    }
    Ok(())
}
