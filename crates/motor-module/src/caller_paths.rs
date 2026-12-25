//! Names a Windows folder to runners, and translates their answers back.
//!
//! Every runner knows a caller's folder as an absolute path below `/Users` or
//! `/home`, which a Windows folder doesn't have. So `C:\Users\Ana\shop` goes to
//! a runner as its stand-in `/Users/win-c/Users/Ana/shop`. A job's output then
//! names the stand-in, or `C:\m\Users\win-c\Users\Ana\shop` in a Windows job,
//! because the Windows runner keeps a caller's `/P` at `C:\m\P`.
//!
//! The stand-in exists only on a connection to a runner: `transport::Channel`
//! translates each frame as it is written or read, before anything is stored or
//! shown. Besides that, only two calculations use it, because their result has
//! to match the runner's or broker's view: the lease's folder hashes and the
//! check of requested files. Everywhere else a path is the real one.
//!
//! On macOS and Linux a folder is its own name and nothing here does any work.

use motor_protocol::{
    output_rewrite::{boundary, rewrite_whole, Rewrite},
    BundleManifest, Frame, RunRequest, SiblingSnapshot, TerminalRecord,
};
use std::{borrow::Cow, collections::BTreeSet, fmt, io};

#[cfg(test)]
mod tests;

/// How this computer names its folders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Caller {
    /// Runners use the same path as this computer (macOS, Linux and WSL2).
    Same,
    /// Runners use the stand-in of a Windows folder.
    Windows,
}

pub(crate) const CALLER: Caller = if cfg!(windows) {
    Caller::Windows
} else {
    Caller::Same
};

/// Why a Windows folder has no stand-in. `Display` tells the person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Unsupported {
    Network,
    NoLetter,
    NotAbsolute,
    Parent,
    Name(String, &'static str),
}

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network => f.write_str(
                r"this folder is on the network; Remote Builds needs a folder on a drive of this computer, for example C:\Users\Ana\shop",
            ),
            Self::NoLetter => f.write_str(
                "this folder is on a volume without a drive letter; give the volume a letter in Disk Management and use that path",
            ),
            Self::NotAbsolute => f.write_str(
                r"this is not a full path; it has to start with a drive letter, for example C:\Users\Ana\shop",
            ),
            Self::Parent => f.write_str("this path contains '..'; write it without"),
            Self::Name(name, why) => write!(
                f,
                "the name {name:?} in this path can't be used on a build computer because {why}; rename it"
            ),
        }
    }
}

/// The drive letter and the components of a Windows path. Empty and `.`
/// components are left out, `..` is kept.
fn drive_path(path: &str) -> Result<(char, Vec<&str>), Unsupported> {
    let separator = ['\\', '/'];
    let (path, verbatim) = match path
        .strip_prefix(r"\\?\")
        .or_else(|| path.strip_prefix(r"\\.\"))
    {
        Some(rest)
            if rest
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case(r"UNC\")) =>
        {
            return Err(Unsupported::Network)
        }
        Some(rest) => (rest, true),
        None if path.starts_with(separator) && path[1..].starts_with(separator) => {
            return Err(Unsupported::Network)
        }
        None => (path, false),
    };
    let mut chars = path.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(letter), Some(':'), Some('\\' | '/')) if letter.is_ascii_alphabetic() => Ok((
            letter,
            path[3..]
                .split(separator)
                .filter(|part| !matches!(*part, "" | "."))
                .collect(),
        )),
        _ if verbatim => Err(Unsupported::NoLetter),
        _ => Err(Unsupported::NotAbsolute),
    }
}

/// Names that a runner cannot create: the rules of the Windows runner, and the
/// length limit of the Linux and macOS file systems. One rule for all, so that
/// a folder doesn't work for one kind of build only.
fn check_name(name: &str) -> Result<(), Unsupported> {
    let refuse = |why| Err(Unsupported::Name(name.to_owned(), why));
    if name.ends_with(['.', ' ']) {
        return refuse("it ends in a dot or a space");
    }
    if name
        .chars()
        .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
    {
        return refuse("it contains a character that Windows doesn't allow in names");
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix).is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    };
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
    {
        return refuse("Windows reserves it for a device");
    }
    if name.len() > 255 {
        return refuse("it is longer than 255 bytes");
    }
    Ok(())
}

/// The path under which runners know the Windows folder or file `path`.
///
/// `path` should be canonical, because its letter case is kept: the disk's own
/// spelling makes every way to write one folder lead to one stand-in.
pub(crate) fn stand_in(path: &str) -> Result<String, Unsupported> {
    let (letter, parts) = drive_path(path)?;
    let mut stand_in = format!("/Users/win-{}", letter.to_ascii_lowercase());
    for part in parts {
        if part == ".." {
            return Err(Unsupported::Parent);
        }
        check_name(part)?;
        stand_in.push('/');
        stand_in.push_str(part);
    }
    Ok(stand_in)
}

/// The Windows path that `stand_in` stands for, or `None` for any other path.
pub(crate) fn real_path(stand_in: &str) -> Option<String> {
    let mut rest = stand_in.strip_prefix("/Users/win-")?.chars();
    let letter = rest.next().filter(char::is_ascii_lowercase)?;
    let rest = rest.as_str();
    if !(rest.is_empty() || rest.starts_with('/')) {
        return None;
    }
    let mut path = format!("{}:", letter.to_ascii_uppercase());
    path.push_str(&rest.replace('/', "\\"));
    if rest.is_empty() {
        path.push('\\');
    }
    Some(path)
}

/// `path` as Windows usually writes it: no `\\?\`, a capital drive letter and
/// backslashes. `real_path(stand_in(path))` gives exactly this spelling.
fn plain(path: &str) -> String {
    match drive_path(path) {
        Ok((letter, parts)) => format!("{}:\\{}", letter.to_ascii_uppercase(), parts.join("\\")),
        Err(Unsupported::Network) => {
            let share = path
                .strip_prefix(r"\\?\UNC\")
                .map_or_else(|| path.to_owned(), |share| format!(r"\\{share}"));
            share.replace('/', "\\")
        }
        Err(_) => path.to_owned(),
    }
}

/// `path` with its beginning spelled like `folder` if it lies in that folder;
/// Windows treats names that differ only in letter case as equal. `spelled` is
/// how the caller wrote `folder`.
fn respelled(path: &str, spelled: &str, folder: &str) -> String {
    let path = plain(path);
    for beginning in [folder, spelled] {
        let beginning = beginning.trim_end_matches('\\');
        let inside: Vec<_> = path.split('\\').collect();
        let count = beginning.split('\\').count();
        if inside.len() > count
            && inside[..count].join("\\").to_lowercase() == beginning.to_lowercase()
        {
            return format!(
                "{}\\{}",
                folder.trim_end_matches('\\'),
                inside[count..].join("\\")
            );
        }
    }
    path
}

/// [`Caller::settle`] for Windows, with `canonical` as the disk.
pub(crate) fn settle_with(
    request: &mut RunRequest,
    returns: &mut [String],
    canonical: impl Fn(&str) -> Option<String>,
) {
    let on_disk = |path: &str| plain(&canonical(path).unwrap_or_else(|| path.to_owned()));
    let spelled = plain(&request.workspace_key);
    for path in [
        &mut request.workspace_key,
        &mut request.repository_root,
        &mut request.cwd,
    ]
    .into_iter()
    .chain(&mut request.siblings)
    {
        *path = on_disk(path);
    }
    for path in returns {
        *path = respelled(path, &spelled, &request.workspace_key);
    }
}

/// What a frame's paths are translated to.
#[derive(Clone, Copy)]
enum Towards {
    Runner,
    Caller,
}

impl Towards {
    /// A field that holds one path and nothing else.
    fn path(self, path: &mut String) -> io::Result<()> {
        match self {
            Self::Runner => {
                *path = stand_in(path).map_err(|why| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("{path}: {why}"))
                })?;
            }
            Self::Caller => {
                if let Some(real) = real_path(path) {
                    *path = real;
                }
            }
        }
        Ok(())
    }

    fn bundles(self, bundles: &mut [BundleManifest]) -> io::Result<()> {
        bundles
            .iter_mut()
            // A Git dependency's bundle is named by its URL.
            .filter(|bundle| !bundle.repository.contains("://"))
            .try_for_each(|bundle| self.path(&mut bundle.repository))
    }

    fn siblings(self, siblings: &mut [SiblingSnapshot]) -> io::Result<()> {
        siblings
            .iter_mut()
            .try_for_each(|sibling| self.path(&mut sibling.canonical_path))
    }

    /// Text for people that may mention a path. Only runners send such text.
    fn text(self, text: &mut String) {
        let Self::Caller = self else { return };
        if let Some(real) = real_text(text.as_bytes(), true) {
            // Rules replace whole paths by valid text, so this always succeeds.
            if let Ok(real) = String::from_utf8(real) {
                *text = real;
            }
        }
    }

    fn texts<'a>(self, texts: impl IntoIterator<Item = &'a mut String>) {
        texts.into_iter().for_each(|text| self.text(text));
    }

    fn terminal(self, terminal: &mut TerminalRecord) {
        self.texts(&mut terminal.refusal_detail);
        self.texts(terminal.workspace_changes.iter_mut().flatten());
        if let Some(files) = &mut terminal.untracked_files {
            self.texts(&mut files.paths);
        }
        if let Some(writes) = &mut terminal.ignored_writes {
            self.texts(&mut writes.sample_paths);
        }
    }

    /// Every variant is named, so that a new frame cannot carry a path past
    /// this translation unnoticed.
    fn frame(self, frame: &mut Frame) -> io::Result<()> {
        match frame {
            Frame::Have { repositories, .. } | Frame::HaveReply { repositories, .. } => {
                for repository in repositories {
                    self.path(&mut repository.repository)?;
                }
            }
            // The command and the caller's environment are written for the
            // system the job runs on, so they stay as they are.
            Frame::Run(run) => {
                self.path(&mut run.workspace_key)?;
                self.path(&mut run.repository_root)?;
                self.path(&mut run.cwd)?;
                run.return_paths
                    .iter_mut()
                    .try_for_each(|path| self.path(path))?;
                self.siblings(&mut run.siblings)?;
                self.bundles(&mut run.bundles)?;
            }
            Frame::Prepare(prepare) => {
                self.path(&mut prepare.workspace_key)?;
                self.path(&mut prepare.repository_root)?;
                self.siblings(&mut prepare.siblings)?;
                self.bundles(&mut prepare.bundles)?;
            }
            Frame::Drop(request) => self.path(&mut request.workspace_key)?,
            // The mapping turns a Windows job's paths into the caller's by
            // removing `C:\m`, which gives a Windows caller no path of its own.
            // Output is already translated here, so nobody needs it.
            Frame::Started { path_mapping, .. } => *path_mapping = None,
            Frame::Refusal(refusal) => self.texts(&mut refusal.detail),
            Frame::Output(output) => {
                if let Some(real) = real_text(&output.bytes.0, false) {
                    output.bytes.0 = real;
                }
            }
            Frame::ReturnResult(result) => {
                for file in result.returned_files.iter_mut().flatten() {
                    self.path(&mut file.path)?;
                }
            }
            Frame::ReturnManifest(manifest) => {
                for file in &mut manifest.files {
                    self.path(&mut file.path)?;
                }
            }
            Frame::Heartbeat {
                queue_status,
                setup,
                ..
            } => {
                if let Some(status) = queue_status {
                    self.texts(&mut status.waiting_on);
                }
                if let Some(setup) = setup {
                    self.text(&mut setup.step);
                }
            }
            Frame::Terminal(terminal) => self.terminal(terminal),
            Frame::JobStatusReply(reply) => {
                self.texts(&mut reply.waiting_on);
                if let Some(terminal) = &mut reply.terminal {
                    self.terminal(terminal);
                }
            }
            Frame::StatusReply(reply) => {
                // A key can be `base:` followed by a path, so it is text here.
                self.texts(
                    reply
                        .status
                        .running_jobs
                        .iter_mut()
                        .map(|job| &mut job.workspace_key),
                );
                for repository in &mut reply.status.repositories {
                    self.path(&mut repository.repository_root)?;
                }
                if let Some(eviction) = reply
                    .disk
                    .as_mut()
                    .and_then(|disk| disk.last_eviction.as_mut())
                {
                    self.text(&mut eviction.path);
                }
            }
            Frame::RemoteCacheCreateOnlyProbe { .. }
            | Frame::RemoteCacheCreateOnlyProbeReply(_)
            | Frame::SetRemoteCacheWriteBlock { .. }
            | Frame::SetRemoteCacheWriteBlockReply { .. }
            | Frame::VerifiedLease(_)
            | Frame::Event(_)
            | Frame::MemorySample(_)
            | Frame::Ack { .. }
            | Frame::TerminalStored { .. }
            | Frame::Hello { .. }
            | Frame::Accepted(_)
            | Frame::BundleChunk { .. }
            | Frame::ReturnChunk(_)
            | Frame::Withdraw { .. }
            | Frame::WithdrawReply { .. }
            | Frame::Attach(_)
            | Frame::HostedTerminal(_)
            | Frame::PrepareAccepted { .. }
            | Frame::Prepared { .. }
            | Frame::DropReply(_)
            | Frame::Status
            | Frame::JobStatus { .. }
            | Frame::Drain { .. }
            | Frame::DrainIfIdle
            | Frame::DrainForActivation
            | Frame::DrainIfIdleReply { .. }
            | Frame::DrainReply { .. }
            | Frame::Resume
            | Frame::ResumeReply { .. }
            | Frame::Cancel(_)
            | Frame::CancelReply(_) => {}
        }
        Ok(())
    }
}

/// `text` with every stand-in replaced by the real path, or `None` if it has
/// none. The rest of a path is not touched, so in a Linux or macOS job's text it
/// keeps forward slashes, which Windows programs accept.
///
/// With `complete` false, `text` is one record of a longer output. A stand-in
/// whose drive part is cut by the end of the record stays as it is: holding it
/// back would lose it for a caller that attaches at the next record.
fn real_text(text: &[u8], complete: bool) -> Option<Vec<u8>> {
    // Nearly all output has no stand-in, and rules are needed only for the
    // drives that occur.
    let drives: BTreeSet<u8> = text
        .windows(6)
        .filter(|w| matches!(w[0], b'/' | b'\\') && &w[1..5] == b"win-")
        .map(|w| w[5])
        .filter(u8::is_ascii_lowercase)
        .collect();
    if drives.is_empty() {
        return None;
    }
    let rules: Vec<_> = drives
        .into_iter()
        .flat_map(|drive| drive_rules(drive.into()))
        .collect();
    rewrite_whole(&rules, text, complete, |rule, next| {
        rule.fixed.ends_with(['/', '\\']) || boundary(next)
    })
}

/// Each way in which a job's output can write the stand-in of a drive.
fn drive_rules(letter: char) -> Vec<Rewrite> {
    let drive = letter.to_ascii_uppercase();
    let mut spellings = vec![
        (format!("/Users/win-{letter}"), format!("{drive}:"), "/"),
        (
            format!("file:///Users/win-{letter}"),
            format!("file:///{drive}:"),
            "/",
        ),
        // Git Bash writes `C:\m` as `/c/m`.
        (
            format!("/c/m/Users/win-{letter}"),
            format!("/{letter}"),
            "/",
        ),
    ];
    // Source code and JSON write each backslash twice.
    for separator in ["\\", "\\\\", "/"] {
        for runner_drive in ['C', 'c'] {
            spellings.push((
                [
                    &format!("{runner_drive}:"),
                    "m",
                    "Users",
                    &format!("win-{letter}"),
                ]
                .join(separator),
                format!("{drive}:"),
                separator,
            ));
        }
    }
    spellings
        .into_iter()
        .flat_map(|(fixed, caller, separator)| {
            // A drive needs its separator even where nothing follows: `C:` alone
            // means the current folder of that drive.
            let caller = format!("{caller}{separator}");
            [
                Rewrite {
                    fixed: format!("{fixed}{separator}"),
                    caller: caller.clone(),
                },
                Rewrite { fixed, caller },
            ]
        })
        .collect()
}

impl Caller {
    /// The name of a canonical path towards runners and the broker.
    pub(crate) fn wire_path(self, path: &str) -> Result<Cow<'_, str>, Unsupported> {
        match self {
            Self::Same => Ok(Cow::Borrowed(path)),
            Self::Windows => stand_in(path).map(Cow::Owned),
        }
    }

    /// Translate a frame that is about to be written to a runner.
    pub(crate) fn outgoing(self, frame: &mut Frame) -> io::Result<()> {
        match self {
            Self::Same => Ok(()),
            Self::Windows => Towards::Runner.frame(frame),
        }
    }

    /// Translate a frame just read from a runner.
    pub(crate) fn incoming(self, frame: &mut Frame) -> io::Result<()> {
        match self {
            Self::Same => Ok(()),
            Self::Windows => Towards::Caller.frame(frame),
        }
    }

    /// Check requested files as the runner will: with the paths it gets.
    pub(crate) fn validate_returns(
        self,
        workspace: &str,
        paths: &[String],
        cap: u64,
        chunked: bool,
    ) -> Result<(), &'static str> {
        if self == Self::Same || paths.is_empty() {
            return motor_protocol::validate_return_request(workspace, paths, cap, chunked);
        }
        let outside = |_| "return_paths_exceeded";
        let workspace = stand_in(workspace).map_err(outside)?;
        let paths = paths
            .iter()
            .map(|path| stand_in(path))
            .collect::<Result<Vec<_>, _>>()
            .map_err(outside)?;
        motor_protocol::validate_return_request(&workspace, &paths, cap, chunked)
    }

    /// Give the folders of a new request the spelling stored on the disk, and
    /// the absolute paths in `returns` the workspace's. Jobs are compared,
    /// stored and shown by these texts, and a runner's answer is translated
    /// back to exactly this form. A folder that cannot be resolved stays as it
    /// is; the later checks of the request say what is wrong with it.
    pub(crate) fn settle(self, request: &mut RunRequest, returns: &mut [String]) {
        if self == Self::Windows {
            settle_with(request, returns, |path| {
                crate::local_files::canonicalize(path)
                    .ok()?
                    .to_str()
                    .map(str::to_owned)
            });
        }
    }

    /// Requested files of the canonical `workspace`, spelled as `settle` does.
    pub(crate) fn returned(self, workspace: &str, paths: &[String]) -> Vec<String> {
        match self {
            Self::Same => paths.to_vec(),
            Self::Windows => paths
                .iter()
                .map(|path| respelled(path, workspace, workspace))
                .collect(),
        }
    }
}
