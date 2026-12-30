//! The shared host/guest protocol for a single disposable job VM.
//!
//! Frames are JSON preceded by a four-byte big-endian payload length. Both peers
//! must validate each incoming and outgoing frame with the same state machine.
//! Transport deadlines, persistence of Started, and VM cleanup belong to the host.
//!
//! One `Frame` type and one framing serve two guest operating systems. The
//! [`Profile`] chosen when a [`Protocol`] or [`Session`] is constructed decides
//! which frames and which order that conversation accepts.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

pub mod archive_time;
pub mod bun;
pub mod cache;
pub mod cache_format;
pub mod cache_steps;
pub mod clock;
pub mod environment;
pub mod parallelism;
pub mod pipestatus;
pub mod returned;
pub mod source_seal;
pub mod transport;
pub mod volume_lock;

/// Version of the Windows profile; the Windows agent sends it in its Hello.
pub const PROTOCOL_VERSION: u32 = 11;
/// Version of the macOS profile, versioned independently of the Windows one.
/// Version 3 agents mount the job's build disk at a fixed guest path outside
/// the shared folders, give it to jobs as `CARGO_TARGET_DIR`, and copy returned
/// files under `target/` into the cargo-home share. Version 2 agents mounted it
/// over the shared `target/` directory, which the guest stopped resolving
/// through the mount after a few seconds, so the runner refuses them.
pub const MACOS_PROTOCOL_VERSION: u32 = 3;
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Longest `BuildRelease` reason a macOS agent may send, in bytes.
pub const MAX_RELEASE_REASON_BYTES: usize = 1024;
/// Maximum total UTF-8 bytes in the Windows change names, before JSON encoding.
pub const MAX_COLLECT_BYTES: usize = 16 * 1024 * 1024;

/// Both the checkout's target junction and Cargo's default point at this cache volume.
pub const CACHE_MOUNT: &str = "C:\\t\\";

/// Staged with the tree, but executed only after the separate Start frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub command: String,
    pub cwd: String,
    pub workspace: String,
    pub env: BTreeMap<String, String>,
    pub source_commit: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    Stdout,
    Stderr,
}

/// Service diagnostics, never subprocess output. Fixed fields keep guest-provided
/// log data bounded and prevent arbitrary messages from entering the host log.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheTimings {
    pub elapsed_ms: u64,
    pub disk_selection_ms: u64,
    /// Time spent initializing a RAW cache disk (native GPT layout plus
    /// format.com). The name is kept from the PowerShell formatter it replaced
    /// because it is part of the wire format.
    pub powershell_ms: u64,
    /// PowerShell Set-Disk time, zero when the native path is used.
    pub set_disk_ms: u64,
    /// Native disk attribute query/update/verification, excluding layout guards.
    pub native_attributes_ms: u64,
    pub volume_ms: u64,
    pub mountpoint_ms: u64,
    pub dirty_check_ms: u64,
    pub folder_acl_ms: u64,
    pub volume_acl_ms: u64,
    pub folder_acl_updated: bool,
    pub volume_acl_updated: bool,
}

/// Tree payloads are chunks of a tar archive. Chunk sizes must account for JSON
/// encoding overhead within the frame cap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Frame {
    Hello {
        version: u32,
        nonce: String,
    },
    SyncClock {
        unix_ms: u64,
    },
    ClockSynchronized {
        correction_ms: i64,
    },
    ClockFailed {
        reason: clock::Refusal,
    },
    CacheMounted {
        timings: CacheTimings,
    },
    CacheProgress {
        step: cache_steps::CacheStep,
        elapsed_ms: u64,
    },
    CacheFailed {
        failure: cache_steps::CacheFailure,
    },
    ReceiveTree {
        bytes: Vec<u8>,
    },
    TreeEnd {
        command: Command,
    },
    TreeReceived {},
    BunPreparationFailed {
        refusal: bun::Refusal,
    },
    Start {},
    RequestReturns {
        request: returned::Request,
    },
    SealSource {
        files: Vec<String>,
    },
    SealSourceEnd {
        identity: String,
        count: u64,
    },
    SourceSealed {
        identity: String,
        count: u64,
    },
    Started {},
    Output {
        stream: Stream,
        bytes: Vec<u8>,
    },
    Exit {
        code: u32,
        /// The exit code of each part of the command's pipeline, as recorded by
        /// the job's own shell. An agent sends it only when the runner asked for
        /// it; see [`pipestatus::REQUEST_ENV`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pipestatus: Option<Vec<i32>>,
    },
    /// The command was terminated by this signal number. Only the macOS profile
    /// accepts it; Windows reports every termination through `Exit`.
    Signal {
        signal: i32,
    },
    /// macOS only: whether the agent released the job's build disk after the
    /// command, sent at most once, after the command's output and before its
    /// `Exit` or `Signal`. `reason` says why not, in at most
    /// `MAX_RELEASE_REASON_BYTES`; the host treats it as untrusted text. A
    /// terminal status without this frame means the disk was not released.
    BuildRelease {
        released: bool,
        reason: String,
    },
    Cancel {},
    Collect {},
    Changed {
        paths: Vec<String>,
    },
    ChangesEnd {
        complete: bool,
    },
    CollectReturns {},
    ReturnChunk {
        bytes: Vec<u8>,
    },
    ReturnFileEnd {
        outcome: returned::Outcome,
    },
    ReturnEnd {},
    Dismount {},
    Dismounted {
        clean: bool,
    },
}

impl Frame {
    /// An `Exit` without a pipeline report.
    pub fn exit(code: u32) -> Self {
        Self::Exit {
            code,
            pipestatus: None,
        }
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// A clean EOF is allowed only between frames. Reject the advertised length
/// before allocating a payload buffer or reading any payload bytes.
pub fn read_frame(reader: &mut impl Read) -> io::Result<Option<Frame>> {
    let mut header = [0; 4];
    loop {
        match reader.read(&mut header[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    reader.read_exact(&mut header[1..])?;
    let length = u32::from_be_bytes(header) as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err(invalid("frame length must be between 1 byte and 1 MiB"));
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload)?;
    serde_json::from_slice(&payload)
        .map(Some)
        .map_err(|error| invalid(format!("malformed agent frame: {error}")))
}

struct BoundedPayload(Vec<u8>);

impl Write for BoundedPayload {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_FRAME_BYTES - self.0.len() {
            return Err(invalid("encoded frame exceeds 1 MiB"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serialize into a bounded buffer first, so an oversized frame writes nothing
/// to the transport and cannot allocate an arbitrarily large encoded payload.
pub fn write_frame(writer: &mut impl Write, frame: &Frame) -> io::Result<()> {
    let mut payload = BoundedPayload(Vec::new());
    serde_json::to_writer(&mut payload, frame)
        .map_err(|error| invalid(format!("cannot encode agent frame: {error}")))?;
    writer.write_all(&(payload.0.len() as u32).to_be_bytes())?;
    writer.write_all(&payload.0)?;
    writer.flush()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peer {
    Host,
    Agent,
}

/// Which guest operating system a conversation serves. The profile is fixed when
/// the conversation is constructed and selects the accepted frames and order;
/// the frame type and framing are the same for both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// The Hyper-V Windows agent: tree upload, cache mount, collection
    /// and dismount around the command.
    Windows,
    /// The macOS VM agent. The host shares the workspace into the guest, so the
    /// conversation carries the command, its output and its termination
    /// without the Windows tree-upload, cache, collection or dismount frames.
    Macos,
}

impl Profile {
    /// The Hello version an agent speaking this profile must send.
    pub fn version(self) -> u32 {
        match self {
            Profile::Windows => PROTOCOL_VERSION,
            Profile::Macos => MACOS_PROTOCOL_VERSION,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    AwaitHello,
    AwaitClock,
    AwaitClockResult,
    ReceivingTree,
    /// macOS only: Hello accepted, waiting for the host's TreeEnd, which carries
    /// the command and no tree chunks.
    AwaitCommand,
    AwaitTreeReceived,
    Ready,
    SealingSource,
    AwaitSourceSealed,
    SourceProtected,
    AwaitStarted,
    Running,
    /// macOS only: the agent reported the build disk's release; the command's
    /// `Exit` or `Signal` follows.
    ReleaseReported,
    Exited,
    Collecting,
    AwaitReturnCollection,
    Returning,
    CollectionComplete,
    AwaitDismounted,
    Complete,
    Failed,
}

/// Tracks both directions of one boot's conversation. Any rejected message
/// poisons the conversation: neither peer may resume or start a second command.
#[derive(Debug)]
pub struct Protocol {
    profile: Profile,
    nonce: String,
    state: State,
    collected_bytes: usize,
    changed_paths: BTreeSet<String>,
    cache_reported: bool,
    cache_progress_frames: u32,
    returns: Option<returned::Request>,
    return_index: usize,
    return_committed: u64,
    return_discarded: u64,
    return_current: u64,
    seal_files: source_seal::PlanBuilder,
    seal_plan: Option<source_seal::Plan>,
}

impl Protocol {
    /// A Windows-profile conversation.
    pub fn new(nonce: impl Into<String>) -> io::Result<Self> {
        Self::with_profile(Profile::Windows, nonce)
    }

    pub fn with_profile(profile: Profile, nonce: impl Into<String>) -> io::Result<Self> {
        let nonce = nonce.into();
        if nonce.is_empty() {
            return Err(invalid("boot nonce must not be empty"));
        }
        Ok(Self {
            profile,
            nonce,
            state: State::AwaitHello,
            collected_bytes: 0,
            changed_paths: BTreeSet::new(),
            cache_reported: false,
            cache_progress_frames: 0,
            returns: None,
            return_index: 0,
            return_committed: 0,
            return_discarded: 0,
            return_current: 0,
            seal_files: source_seal::PlanBuilder::default(),
            seal_plan: None,
        })
    }

    pub fn profile(&self) -> Profile {
        self.profile
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn collected_bytes(&self) -> usize {
        self.collected_bytes
    }

    pub fn changed_paths(&self) -> &BTreeSet<String> {
        &self.changed_paths
    }

    /// `sender` identifies the actual transport direction, not a field provided
    /// by the untrusted peer. Call before acting on a received message.
    pub fn accept(&mut self, sender: Peer, frame: &Frame) -> io::Result<()> {
        let next = match self.profile {
            Profile::Windows => self.transition(sender, frame),
            Profile::Macos => self.macos_transition(sender, frame),
        };
        match next {
            Ok(state) => {
                self.state = state;
                Ok(())
            }
            Err(error) => {
                self.state = State::Failed;
                Err(error)
            }
        }
    }

    fn check_hello(&self, version: u32, nonce: &str) -> io::Result<()> {
        if version != self.profile.version() {
            return Err(invalid(format!(
                "unsupported agent protocol version {version}"
            )));
        }
        if nonce != self.nonce {
            return Err(invalid("agent hello boot nonce mismatch"));
        }
        Ok(())
    }

    /// The macOS sequence: Hello, TreeEnd, Started, any
    /// number of Output, then Exit or Signal. Cancel is allowed while the
    /// command is starting or running. Every other frame, including the Windows
    /// cache, tree-chunk, collect and dismount frames, poisons the conversation.
    fn macos_transition(&mut self, sender: Peer, frame: &Frame) -> io::Result<State> {
        use Frame::*;
        use Peer::{Agent, Host};
        use State::*;

        let next = match (self.state, sender, frame) {
            (AwaitHello, Agent, Hello { version, nonce }) => {
                self.check_hello(*version, nonce)?;
                AwaitCommand
            }
            (AwaitCommand, Host, TreeEnd { command }) => {
                command.validate_posix()?;
                AwaitStarted
            }
            (AwaitStarted, Agent, Started {}) => Running,
            (AwaitStarted | Running | ReleaseReported, Host, Cancel {}) => self.state,
            (Running, Agent, Output { .. }) => Running,
            (Running, Agent, BuildRelease { reason, .. }) => {
                if reason.len() > MAX_RELEASE_REASON_BYTES {
                    return Err(invalid(format!(
                        "build release reason longer than {MAX_RELEASE_REASON_BYTES} bytes"
                    )));
                }
                ReleaseReported
            }
            (Running | ReleaseReported, Agent, Exit { .. }) => Complete,
            (Running | ReleaseReported, Agent, Signal { signal }) => {
                if *signal <= 0 {
                    return Err(invalid(format!("invalid termination signal {signal}")));
                }
                Complete
            }
            _ => {
                return Err(invalid(format!(
                    "out-of-order agent frame from {sender:?} in {:?}",
                    self.state
                )));
            }
        };
        Ok(next)
    }

    fn transition(&mut self, sender: Peer, frame: &Frame) -> io::Result<State> {
        use Frame::*;
        use Peer::{Agent, Host};
        use State::*;

        let next = match (self.state, sender, frame) {
            (AwaitHello, Agent, Hello { version, nonce }) => {
                self.check_hello(*version, nonce)?;
                AwaitClock
            }
            (AwaitClock, Host, SyncClock { .. }) => AwaitClockResult,
            (AwaitClockResult, Agent, ClockSynchronized { .. }) => ReceivingTree,
            (AwaitClockResult, Agent, ClockFailed { .. }) => Failed,
            (ReceivingTree, Host, ReceiveTree { .. }) => ReceivingTree,
            (ReceivingTree | AwaitTreeReceived, Agent, CacheMounted { .. })
                if !self.cache_reported =>
            {
                self.cache_reported = true;
                self.state
            }
            (ReceivingTree | AwaitTreeReceived, Agent, CacheProgress { .. })
                if !self.cache_reported && self.cache_progress_frames < 64 =>
            {
                self.cache_progress_frames += 1;
                self.state
            }
            (ReceivingTree | AwaitTreeReceived, Agent, CacheFailed { failure })
                if !self.cache_reported =>
            {
                failure.validate()?;
                Failed
            }
            (ReceivingTree, Host, TreeEnd { command }) => {
                command.validate()?;
                AwaitTreeReceived
            }
            (AwaitTreeReceived, Agent, TreeReceived {}) => Ready,
            (AwaitTreeReceived, Agent, BunPreparationFailed { refusal }) => {
                refusal.validate()?;
                Failed
            }
            (SourceProtected, Host, Start {}) => AwaitStarted,
            (Ready, Host, RequestReturns { request }) if self.returns.is_none() => {
                request.validate()?;
                self.returns = Some(request.clone());
                Ready
            }
            (Ready | SealingSource, Host, SealSource { files }) => {
                self.seal_files.extend(files.clone())?;
                source_seal::Plan::new(files.clone())?;
                SealingSource
            }
            (Ready | SealingSource, Host, SealSourceEnd { identity, count }) => {
                let plan = std::mem::take(&mut self.seal_files).finish()?;
                if !plan.matches(identity, *count) {
                    return Err(invalid("source seal plan identity/count mismatch"));
                }
                self.seal_plan = Some(plan);
                AwaitSourceSealed
            }
            (AwaitSourceSealed, Agent, SourceSealed { identity, count }) => {
                if !self.seal_plan.as_ref().unwrap().matches(identity, *count) {
                    return Err(invalid("source seal acknowledgement mismatch"));
                }
                SourceProtected
            }
            (AwaitStarted, Agent, Started {}) => Running,
            (AwaitStarted | Running, Host, Cancel {}) => self.state,
            (Running, Agent, Output { .. }) => Running,
            (Running, Agent, Exit { .. }) => Exited,
            (Exited, Host, Collect {}) => Collecting,
            (Collecting, Agent, Changed { paths }) => {
                for path in paths {
                    validate_archive_path(path)?;
                    if !path.starts_with("m/") || path.ends_with('/') {
                        return Err(invalid(format!("change is not a source file path: {path}")));
                    }
                    if path.len() > MAX_COLLECT_BYTES - self.collected_bytes {
                        return Err(invalid("changed paths exceed 16 MiB"));
                    }
                    if !self.changed_paths.insert(path.clone()) {
                        return Err(invalid(format!("duplicate changed path: {path}")));
                    }
                    self.collected_bytes += path.len();
                }
                Collecting
            }
            (Collecting, Agent, ChangesEnd { complete }) => {
                if !complete {
                    self.changed_paths.clear();
                }
                if self.returns.is_some() {
                    AwaitReturnCollection
                } else {
                    CollectionComplete
                }
            }
            (AwaitReturnCollection, Host, CollectReturns {}) => Returning,
            (Returning, Agent, ReturnChunk { bytes }) => {
                let request = self.returns.as_ref().unwrap();
                if self.return_index >= request.paths.len()
                    || bytes.is_empty()
                    || bytes.len() > returned::CHUNK_BYTES
                    || self.return_committed
                        + self.return_discarded
                        + self.return_current
                        + bytes.len() as u64
                        > request.max_bytes
                {
                    return Err(invalid("returned-file chunk exceeds negotiated limits"));
                }
                self.return_current += bytes.len() as u64;
                Returning
            }
            (Returning, Agent, ReturnFileEnd { outcome }) => {
                if self.return_index >= self.returns.as_ref().unwrap().paths.len() {
                    return Err(invalid("unexpected returned-file outcome"));
                }
                if let returned::Outcome::Returned { size, sha256 } = outcome {
                    if *size != self.return_current
                        || sha256.len() != 64
                        || !sha256.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        return Err(invalid("invalid returned-file size or digest"));
                    }
                    self.return_committed += size;
                } else {
                    self.return_discarded += self.return_current;
                }
                self.return_index += 1;
                self.return_current = 0;
                Returning
            }
            (Returning, Agent, ReturnEnd {})
                if self.return_index == self.returns.as_ref().unwrap().paths.len() =>
            {
                CollectionComplete
            }
            (State::CollectionComplete, Host, Dismount {}) => AwaitDismounted,
            (AwaitDismounted, Agent, Dismounted { clean: true }) => Complete,
            (AwaitDismounted, Agent, Dismounted { clean: false }) => {
                return Err(invalid("agent reported an unclean cache dismount"));
            }
            _ => {
                return Err(invalid(format!(
                    "out-of-order agent frame from {sender:?} in {:?}",
                    self.state
                )));
            }
        };
        Ok(next)
    }
}

/// A peer's validated framing entry points. A transport or framing error makes
/// the session unusable, just like a protocol violation.
#[derive(Debug)]
pub struct Session {
    peer: Peer,
    protocol: Protocol,
}

impl Session {
    /// A Windows-profile session.
    pub fn new(peer: Peer, nonce: impl Into<String>) -> io::Result<Self> {
        Self::with_profile(peer, Profile::Windows, nonce)
    }

    pub fn with_profile(
        peer: Peer,
        profile: Profile,
        nonce: impl Into<String>,
    ) -> io::Result<Self> {
        Ok(Self {
            peer,
            protocol: Protocol::with_profile(profile, nonce)?,
        })
    }

    pub fn profile(&self) -> Profile {
        self.protocol.profile()
    }

    pub fn state(&self) -> State {
        self.protocol.state()
    }

    pub fn send(&mut self, writer: &mut impl Write, frame: &Frame) -> io::Result<()> {
        self.protocol.accept(self.peer, frame)?;
        if let Err(error) = write_frame(writer, frame) {
            self.protocol.state = State::Failed;
            return Err(error);
        }
        Ok(())
    }

    pub fn receive(&mut self, reader: &mut impl Read) -> io::Result<Option<Frame>> {
        let sender = match self.peer {
            Peer::Host => Peer::Agent,
            Peer::Agent => Peer::Host,
        };
        let result = match read_frame(reader) {
            Ok(Some(frame)) => self.protocol.accept(sender, &frame).map(|()| Some(frame)),
            Ok(None) if self.state() == State::Complete => Ok(None),
            Ok(None) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                match self.profile() {
                    Profile::Windows => "agent session closed before dismount",
                    Profile::Macos => "agent session closed before exit or signal",
                },
            )),
            Err(error) => Err(error),
        };
        if result.is_err() {
            self.protocol.state = State::Failed;
        }
        result
    }
}

pub const SERVICE_NAME: &str = "motor-winagent";
pub const JOB_USER: &str = "motor-job";
pub const CACHE_LABEL: &str = "motor-target";
pub const CHUNK_BYTES: usize = 128 * 1024;

/// NTFS Modify rights, excluding permission/owner changes, with inheritance to
/// both files and directories. Values are portable for host-side ACL tests.
pub const CACHE_MODIFY_MASK: u32 = 0x0013_01bf;
pub const CACHE_INHERIT_FLAGS: u8 = 0x03;

/// A parsed ordinary allow/deny ACE; SID bytes are compared without name lookup.
#[derive(Clone, Debug)]
pub struct CacheAce {
    pub allow: bool,
    pub mask: u32,
    pub flags: u8,
    pub sid: Vec<u8>,
}

/// Detect the exact explicit root grant installed by the agent. Inherited or
/// inherit-only ACEs do not suffice: the root itself must grant Modify, and its
/// files/directories must inherit it. A matching grant avoids Windows' recursive
/// propagation when SetSecurityInfo is called, even with an unchanged DACL.
pub fn cache_has_modify_grant(aces: &[CacheAce], sid: &[u8]) -> bool {
    aces.iter().any(|ace| {
        ace.allow
            && ace.mask == CACHE_MODIFY_MASK
            && ace.flags == CACHE_INHERIT_FLAGS
            && ace.sid == sid
    })
}

/// Windows rejects these names even when followed by an extension.
pub fn validate_component(component: &str) -> io::Result<()> {
    if component.is_empty()
        || component == "."
        || component == ".."
        || component.ends_with(['.', ' '])
        || component
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
    {
        return Err(invalid(format!(
            "invalid Windows path component: {component:?}"
        )));
    }
    let stem = component
        .split('.')
        .next()
        .unwrap()
        .trim_end_matches(' ')
        .to_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    if device {
        return Err(invalid(format!(
            "reserved Windows device path: {component:?}"
        )));
    }
    Ok(())
}

pub fn validate_archive_path(path: &str) -> io::Result<()> {
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut components = path.split('/');
    if !matches!(components.next(), Some("m" | "cargo-home" | "bun-seed")) {
        return Err(invalid(format!(
            "archive path must be under m/, cargo-home/ or bun-seed/: {path:?}"
        )));
    }
    for component in components {
        validate_component(component)
            .map_err(|error| invalid(format!("archive path {path:?}: {error}")))?;
    }
    Ok(())
}

pub fn mapped_cwd(posix: &str) -> io::Result<String> {
    let relative = posix
        .strip_prefix('/')
        .ok_or_else(|| invalid(format!("cwd is not an absolute POSIX path: {posix:?}")))?;
    if relative.is_empty() {
        return Ok("C:\\m".into());
    }
    for component in relative.split('/') {
        validate_component(component)
            .map_err(|error| invalid(format!("caller path {posix:?}: {error}")))?;
    }
    Ok(format!("C:\\m\\{}", relative.replace('/', "\\")))
}

impl Command {
    pub fn validate(&self) -> io::Result<()> {
        mapped_cwd(&self.cwd)?;
        mapped_cwd(&self.workspace)?;
        self.validate_text()
    }

    /// The macOS guest uses caller paths as they are, so Windows name rules do
    /// not apply. Paths must still be absolute and normalized: no empty, `.` or
    /// `..` components and no NUL.
    pub fn validate_posix(&self) -> io::Result<()> {
        for path in [&self.cwd, &self.workspace] {
            let relative = path
                .strip_prefix('/')
                .ok_or_else(|| invalid(format!("path is not an absolute POSIX path: {path:?}")))?;
            if relative.contains('\0')
                || (!relative.is_empty()
                    && relative
                        .split('/')
                        .any(|component| matches!(component, "" | "." | "..")))
            {
                return Err(invalid(format!("path is not normalized: {path:?}")));
            }
        }
        self.validate_text()
    }

    fn validate_text(&self) -> io::Result<()> {
        if self.command.contains('\0')
            || self.source_commit.contains('\0')
            || self.env.iter().any(|(key, value)| {
                key.is_empty() || key.contains(['=', '\0']) || value.contains('\0')
            })
        {
            return Err(invalid(
                "command or environment contains an invalid NUL or key",
            ));
        }
        Ok(())
    }

    /// Overlay the loaded user's Windows environment without inheriting service variables.
    /// Agent-owned values still take precedence over accepted request values.
    /// Go gets the guest's processor count; `parallelism` fills unset Cargo and test counts.
    pub fn environment(
        &self,
        profile: &str,
        base: BTreeMap<String, String>,
        git_bin: &str,
        processors: u32,
        parallelism: u32,
    ) -> io::Result<BTreeMap<String, String>> {
        self.validate()?;
        let cargo_home = format!("{profile}\\.cargo");
        let go_home = format!("{CACHE_MOUNT}.go");
        let mut env: BTreeMap<_, _> = base
            .into_iter()
            .map(|(key, value)| (key.to_uppercase(), value))
            .collect();
        let forced = [
            (
                "PATH",
                environment::job_path(env.get("PATH").map_or("", String::as_str), git_bin),
            ),
            ("RUSTUP_HOME", "C:\\rust\\rustup".into()),
            ("HOME", profile.into()),
            ("USERPROFILE", profile.into()),
            ("CARGO_HOME", cargo_home.clone()),
            ("TMP", format!("{profile}\\AppData\\Local\\Temp")),
            ("TEMP", format!("{profile}\\AppData\\Local\\Temp")),
            ("CARGO_NET_OFFLINE", "true".into()),
            ("BUN_INSTALL_CACHE_DIR", bun::CACHE_DIR.into()),
            ("GOTOOLCHAIN", "local".into()),
            ("GOPROXY", go_proxy(std::path::Path::new(&cargo_home))?),
            ("GOCACHE", format!("{go_home}\\build")),
            ("GOMODCACHE", format!("{go_home}\\pkg\\mod")),
            ("GOPATH", go_home),
            ("GOMAXPROCS", processors.to_string()),
            ("CARGO_NET_GIT_FETCH_WITH_CLI", "true".into()),
            ("GIT_CONFIG_GLOBAL", format!("{cargo_home}\\gitconfig")),
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
            ("GIT_CONFIG_COUNT", "0".into()),
            ("GIT_ALLOW_PROTOCOL", "file".into()),
            ("GIT_TERMINAL_PROMPT", "0".into()),
            ("CK_REMOTE_SOURCE_COMMIT", self.source_commit.clone()),
            ("SYSTEMROOT", "C:\\Windows".into()),
            ("SYSTEMDRIVE", "C:".into()),
        ];
        let mut request = BTreeMap::new();
        for (key, value) in &self.env {
            // A message to the agent, not part of the job's environment.
            if key.eq_ignore_ascii_case(pipestatus::REQUEST_ENV) {
                continue;
            }
            if key.to_ascii_uppercase().starts_with("GIT_CONFIG_")
                || key.eq_ignore_ascii_case("GIT_CONFIG")
                || !forced
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(key))
            {
                let canonical = key.to_uppercase();
                if request.insert(canonical, value.clone()).is_some() {
                    return Err(invalid(format!(
                        "duplicate case-insensitive environment key: {key}"
                    )));
                }
            }
        }
        env.extend(request);
        let parallelism = parallelism.to_string();
        for (key, value) in [
            ("CARGO_TARGET_DIR", CACHE_MOUNT.trim_end_matches('\\')),
            ("CARGO_BUILD_JOBS", parallelism.as_str()),
            ("RUST_TEST_THREADS", parallelism.as_str()),
            ("NEXTEST_TEST_THREADS", parallelism.as_str()),
        ] {
            env.entry(key.into()).or_insert_with(|| value.into());
        }
        for (key, value) in forced {
            env.insert(key.into(), value);
        }
        #[cfg(windows)]
        match git_rewrite_environment(std::path::Path::new(&cargo_home)) {
            Ok(git) => env.extend(git),
            Err(error) if cfg!(test) && error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(env)
    }
}

// Git dependency rewrites only apply inside the Windows job VM; tests exercise
// them on every platform.
#[cfg(any(windows, test))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitRewriteManifest {
    schema: u32,
    routes: Vec<GitRewrite>,
}

#[cfg(any(windows, test))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitRewrite {
    url: String,
    mirror: String,
}

fn go_proxy(cargo_home: &std::path::Path) -> io::Result<String> {
    let proxy = cargo_home.join("go-proxy");
    if std::fs::symlink_metadata(&proxy).is_ok_and(|meta| meta.is_dir() && !is_reparse(&meta)) {
        local_file_url(&proxy)
    } else {
        Ok("off".into())
    }
}

fn local_file_url(path: &std::path::Path) -> io::Result<String> {
    let path = path
        .to_str()
        .ok_or_else(|| invalid("file URL path is not UTF-8"))?
        .replace('\\', "/");
    if path.starts_with("//") {
        return Err(invalid("UNC file URL path is not supported"));
    }
    let absolute = if path.starts_with('/') {
        path
    } else if matches!(path.as_bytes(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic()) {
        format!("/{path}")
    } else {
        return Err(invalid("file URL path is not absolute"));
    };
    let mut encoded = String::with_capacity(absolute.len());
    for byte in absolute.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    Ok(format!("file://{encoded}"))
}

/// The job rewrites each declared Git source to a local file mirror, so the
/// original URL is only an identifier that is never contacted. Accept the
/// same schemes as the runner (https, http, ssh, git), including an ssh
/// username such as `git@`, and refuse any password or control characters.
#[cfg(any(windows, test))]
fn job_git_rewrite_url_allowed(url: &str) -> bool {
    if url.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !matches!(scheme, "https" | "http" | "ssh" | "git") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return false;
    }
    if let Some((userinfo, host)) = authority.rsplit_once('@')
        && (userinfo.is_empty() || host.is_empty() || userinfo.contains(':'))
    {
        return false;
    }
    true
}

#[cfg(any(windows, test))]
fn git_rewrite_environment(cargo_home: &std::path::Path) -> io::Result<BTreeMap<String, String>> {
    safe_directory(cargo_home)?;
    let path = cargo_home.join("git-rewrites.json");
    let manifest_metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let manifest: GitRewriteManifest = if let Some(metadata) = &manifest_metadata {
        if !metadata.is_file() || is_reparse(metadata) {
            return Err(invalid("job Git rewrite manifest is not a regular file"));
        }
        serde_json::from_slice(&std::fs::read(&path)?)
            .map_err(|error| invalid(error.to_string()))?
    } else {
        // A non-Cargo snapshot has no packaged dependency routes.
        GitRewriteManifest {
            schema: 1,
            routes: Vec::new(),
        }
    };
    if manifest.schema != 1 {
        return Err(invalid("unsupported job Git rewrite manifest schema"));
    }
    let global = cargo_home.join("gitconfig");
    match std::fs::symlink_metadata(&global) {
        Ok(metadata) if metadata.is_file() && !is_reparse(&metadata) => {}
        // Git accepts a missing global config. Keep its path pinned to the job
        // home instead of inheriting the service account's configuration.
        Err(error) if manifest_metadata.is_none() && error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
        Ok(_) => return Err(invalid("job Git config is not a regular file")),
    }
    let mut env = BTreeMap::from([
        (
            "GIT_CONFIG_GLOBAL".to_owned(),
            global.to_string_lossy().into_owned(),
        ),
        ("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned()),
        ("GIT_ALLOW_PROTOCOL".to_owned(), "file".to_owned()),
        ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
        ("CARGO_NET_GIT_FETCH_WITH_CLI".to_owned(), "true".to_owned()),
        (
            "GIT_CONFIG_COUNT".to_owned(),
            manifest.routes.len().to_string(),
        ),
    ]);
    for (index, route) in manifest.routes.into_iter().enumerate() {
        if !job_git_rewrite_url_allowed(&route.url) {
            return Err(invalid(
                "job Git rewrite URL is not an allowed credential-free URL",
            ));
        }
        let relative = std::path::Path::new(&route.mirror);
        if relative.is_absolute()
            || relative.components().next()
                != Some(std::path::Component::Normal(std::ffi::OsStr::new(
                    "git-mirrors",
                )))
            || relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(invalid(
                "job Git rewrite path is outside cargo-home/git-mirrors",
            ));
        }
        let mut mirror = cargo_home.to_path_buf();
        for component in relative.components() {
            mirror.push(component);
            let metadata = std::fs::symlink_metadata(&mirror)?;
            if !metadata.is_dir() || is_reparse(&metadata) {
                return Err(invalid(format!(
                    "job Git mirror is not a real directory: {}",
                    mirror.display()
                )));
            }
        }
        let local = local_file_url(&mirror)?;
        env.insert(
            format!("GIT_CONFIG_KEY_{index}"),
            format!("url.{local}.insteadOf"),
        );
        env.insert(format!("GIT_CONFIG_VALUE_{index}"), route.url);
    }
    Ok(env)
}

#[cfg(any(windows, test))]
fn cargo_workspace_header(path: &std::path::Path) -> io::Result<bool> {
    let mut text = String::new();
    open_source_file(path)?.read_to_string(&mut text)?;
    // The guest has no TOML parser. A strict header check cannot validate a
    // malformed manifest; Cargo still rejects it when building that package.
    for line in text.lines() {
        if line.contains("\"\"\"") || line.contains("'''") {
            // A later line that looks like a header could be part of a string.
            return Err(invalid(
                "cannot classify a manifest with a multiline string",
            ));
        }
        let header = line.split('#').next().unwrap().trim_matches([' ', '\t']);
        if let Some(table) = header
            .strip_prefix('[')
            .and_then(|name| name.strip_suffix(']'))
            && table.trim_matches([' ', '\t']) == "workspace"
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(any(windows, test))]
fn separate_cargo_workspace(source_root: &std::path::Path, directory: &str) -> io::Result<bool> {
    let mut path = source_root.to_path_buf();
    let mut parents = Vec::new();
    let mut enclosing_workspace = false;
    for component in directory.split('/') {
        // Keep the ancestor handles open, as collection does, so Windows
        // cannot replace a directory with a junction while we read below it.
        parents.push(source_directory(&path)?);
        match cargo_workspace_header(&path.join("Cargo.toml")) {
            Ok(workspace) => enclosing_workspace |= workspace,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        path.push(component);
    }
    if !enclosing_workspace {
        return Ok(true);
    }
    let _directory = source_directory(&path)?;
    cargo_workspace_header(&path.join("Cargo.toml"))
}

/// Populate Cargo's own Git cache from the shipped mirrors before an offline
/// command. Cargo's offline switch refuses even a file-only Git rewrite when
/// its `git/db` is empty, so only these fetches temporarily lift that switch.
/// They run inside the job's networkless VM, with Git restricted to file URLs,
/// under the same unprivileged token and process bounds as the caller command.
#[cfg(any(windows, test))]
pub fn command_with_git_cache(
    command: &str,
    cargo_home: &std::path::Path,
    source_root: &std::path::Path,
    files: &Inventory,
) -> io::Result<String> {
    if git_rewrite_environment(cargo_home)?["GIT_CONFIG_COUNT"] == "0" {
        return Ok(command.to_owned());
    }
    let selection = match open_source_file(&cargo_home.join(CARGO_FETCH_MANIFESTS)) {
        Ok(file) => Some(
            serde_json::from_reader::<_, Vec<String>>(file)
                .map_err(|error| invalid(error.to_string()))?,
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut script = String::new();
    let legacy = selection.is_none();
    let manifests = selection.unwrap_or_else(|| {
        files
            .keys()
            .filter_map(|name| name.strip_suffix("/Cargo.lock"))
            .map(|dir| format!("{dir}/Cargo.toml"))
            .collect()
    });
    for manifest in manifests {
        if !files.contains_key(&manifest) {
            if legacy {
                continue;
            }
            return Err(invalid("prepared Cargo manifest is not in the source tree"));
        }
        let directory = manifest
            .strip_suffix("/Cargo.toml")
            .ok_or_else(|| invalid("invalid prepared Cargo manifest name"))?;
        if !files.contains_key(&format!("{directory}/Cargo.lock")) {
            return Err(invalid("prepared Cargo lockfile is not in the source tree"));
        }
        let relative = manifest
            .strip_prefix("m/")
            .ok_or_else(|| invalid("manifest outside source root"))?;
        for component in relative.split('/') {
            validate_component(component)?;
        }
        // Old runners did not send a selection; retain their workspace detection.
        if legacy
            && let Some((directory, _)) = relative.rsplit_once('/')
            && !separate_cargo_workspace(source_root, directory).unwrap_or(true)
        {
            continue;
        }
        let path = source_root.join(relative);
        let path = path
            .to_str()
            .ok_or_else(|| invalid("manifest path is not UTF-8"))?
            .replace('\\', "/")
            .replace('\'', "'\\''");
        // Preparation shares stderr with the caller. Keep errors but suppress
        // Cargo's package progress, even when the caller never invokes Cargo.
        script.push_str(&format!("CARGO_NET_OFFLINE=false cargo fetch --quiet --locked --manifest-path '{path}' || printf '%s\\n' 'warning: Git cache preparation failed' >&2;\n"));
    }
    script.push_str(command);
    Ok(script)
}

/// A runner-owned Cargo-home file listing the workspace manifests it prepared.
pub const CARGO_FETCH_MANIFESTS: &str = "motor-cargo-fetch.json";

/// Preflight the complete archive before writing any files. Directory prefixes
/// participate in collision detection, so `a/x` and `A/y` cannot merge silently.
pub fn validate_tree(reader: &mut (impl Read + io::Seek)) -> io::Result<()> {
    reader.rewind()?;
    let mut archive = tar::Archive::new(&mut *reader);
    let mut names = BTreeMap::<String, String>::new();
    let mut entries = std::collections::BTreeSet::new();
    let mut bun_seed = false;
    let mut bun_manifest = false;
    for entry in archive.entries()? {
        let mut entry = entry?;
        archive_time::modified(&mut entry)?;
        let bytes = entry.path_bytes();
        let path = std::str::from_utf8(&bytes).map_err(|_| invalid("tar path is not UTF-8"))?;
        let kind = entry.header().entry_type();
        if !kind.is_file() && !kind.is_dir() {
            return Err(invalid(format!(
                "tar links and non-file members are forbidden: {path}"
            )));
        }
        validate_archive_path(path)?;
        if path.trim_end_matches('/') == "bun-seed" || path.starts_with("bun-seed/") {
            bun::validate_seed_member(path, kind.is_dir())?;
            bun_seed = true;
            bun_manifest |= path == "bun-seed/manifest.json";
        }
        let path = path.trim_end_matches('/');
        if !entry.header().entry_type().is_dir() && matches!(path, "m" | "cargo-home" | "bun-seed")
        {
            return Err(invalid(format!(
                "archive prefix must be a directory: {path}"
            )));
        }
        if !entries.insert(path.to_owned()) {
            return Err(invalid(format!("duplicate tar path: {path}")));
        }
        let mut prefix = String::new();
        for component in path.split('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            if let Some(previous) = names.insert(prefix.to_uppercase(), prefix.clone())
                && previous != prefix
            {
                return Err(invalid(format!(
                    "case-colliding tar paths: {previous} and {prefix}"
                )));
            }
        }
    }
    if bun_seed && !bun_manifest {
        return Err(invalid("Bun seed digest manifest is missing"));
    }
    reader.rewind()
}

fn safe_directory(path: &std::path::Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !is_reparse(&metadata) => Ok(()),
        Ok(_) => Err(invalid(format!(
            "extraction directory is not a real directory: {}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => std::fs::create_dir(path),
        Err(error) => Err(error),
    }
}

fn is_reparse(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn open_source_file(path: &std::path::Path) -> io::Result<std::fs::File> {
    if is_reparse(&std::fs::symlink_metadata(path)?) {
        return Err(invalid("source file is a reparse point"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000).share_mode(1); // OPEN_REPARSE_POINT, FILE_SHARE_READ
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_reparse(&metadata) {
        return Err(invalid(
            "source file changed into a reparse point or non-file",
        ));
    }
    Ok(file)
}

fn source_directory(path: &std::path::Path) -> io::Result<std::fs::File> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || is_reparse(&metadata) {
        return Err(invalid("source directory is not a physical directory"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Deny write/delete sharing while resolving children, so an ancestor
        // cannot be renamed or turned into a reparse point during the walk.
        options.custom_flags(0x02200000).share_mode(1); // OPEN_REPARSE_POINT | BACKUP_SEMANTICS
    }
    let directory = options.open(path)?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() || is_reparse(&metadata) {
        return Err(invalid("source directory changed into a reparse point"));
    }
    Ok(directory)
}

/// Roots must already exist and be owned by the job user. Extraction never uses
/// tar-supplied permissions, ownership, symlinks, or absolute paths.
pub fn unpack_tree(
    reader: &mut (impl Read + io::Seek),
    source_root: &std::path::Path,
    cargo_home: &std::path::Path,
) -> io::Result<()> {
    validate_tree(reader)?;
    safe_directory(source_root)?;
    safe_directory(cargo_home)?;
    for entry in tar::Archive::new(reader).entries()? {
        let mut entry = entry?;
        let modified = archive_time::modified(&mut entry)?;
        let bytes = entry.path_bytes();
        let path = std::str::from_utf8(&bytes).map_err(|_| invalid("tar path is not UTF-8"))?;
        let mut components = path.trim_end_matches('/').split('/');
        let mut dest = match components.next() {
            Some("m") => source_root.to_path_buf(),
            Some("cargo-home") => cargo_home.to_path_buf(),
            Some("bun-seed") => continue,
            _ => unreachable!(),
        };
        let components: Vec<_> = components.collect();
        for (index, component) in components.iter().enumerate() {
            dest.push(component);
            if index + 1 < components.len() || entry.header().entry_type().is_dir() {
                safe_directory(&dest)?;
            }
        }
        if entry.header().entry_type().is_file() {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&dest)?;
            io::copy(&mut entry, &mut file)?;
            file.set_times(std::fs::FileTimes::new().set_modified(modified))?;
        }
    }
    Ok(())
}

pub fn rewrite_local_registry_config(cargo_home: &std::path::Path) -> io::Result<()> {
    safe_directory(cargo_home)?;
    let config_path = cargo_home.join("config.toml");
    let metadata = match std::fs::symlink_metadata(&config_path) {
        Ok(metadata) => metadata,
        // A snapshot of a non-Cargo project need not include a generated Cargo
        // config. Only relocate the native preparer's config when present.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || is_reparse(&metadata) {
        return Err(invalid(format!(
            "job Cargo config is not a regular file: {}",
            config_path.display()
        )));
    }
    let original = std::fs::read_to_string(&config_path)?;
    if !original
        .lines()
        .any(|line| line.trim() == "[source.motor-local]")
    {
        return Ok(());
    }

    let local_registry = cargo_home.join("local-registry");
    safe_directory(&local_registry)?;
    if !local_registry.is_absolute() {
        return Err(invalid("guest local Cargo registry path is not absolute"));
    }
    let escaped_path = local_registry
        .to_str()
        .ok_or_else(|| invalid("guest local Cargo registry path is not UTF-8"))?
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let mut section = String::new();
    let mut replacements = 0;
    let mut rewritten = String::with_capacity(original.len());
    for line in original.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed.to_owned();
        }
        if section == "[source.motor-local]"
            && trimmed
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == "local-registry")
        {
            replacements += 1;
            let indentation = &line[..line.len() - line.trim_start().len()];
            rewritten.push_str(indentation);
            rewritten.push_str(&format!("local-registry = \"{escaped_path}\"\n"));
        } else {
            rewritten.push_str(line);
            rewritten.push('\n');
        }
    }
    if replacements != 1 {
        return Err(invalid(format!(
            "expected one local-registry path in job Cargo config, found {replacements}"
        )));
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&config_path)?;
    file.write_all(rewritten.as_bytes())?;
    file.sync_all()
}

pub type Inventory = BTreeMap<String, [u8; 32]>;

/// Target directories live on the cache disk and must never enter collected
/// source changes. Hash link text, never the contents of a link's target.
pub fn inventory(root: &std::path::Path) -> io::Result<Inventory> {
    use sha2::{Digest, Sha256};
    fn walk(
        root: &std::path::Path,
        dir: &std::path::Path,
        files: &mut Inventory,
    ) -> io::Result<()> {
        let _directory = source_directory(dir)?;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| invalid("source path is not UTF-8"))?;
            validate_component(&name)?;
            if name.eq_ignore_ascii_case("target") {
                continue;
            }
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            if !is_reparse(&metadata) && metadata.is_dir() {
                walk(root, &path, files)?;
            } else {
                let mut digest = Sha256::new();
                if is_reparse(&metadata) {
                    // read_link understands symbolic links and directory junctions;
                    // unsupported reparse tags fail rather than becoming traversal.
                    let target = std::fs::read_link(&path)?;
                    let target = target
                        .to_str()
                        .ok_or_else(|| invalid("link target is not UTF-8"))?;
                    digest.update(b"link\0");
                    digest.update(target.as_bytes());
                } else if metadata.is_file() {
                    digest.update(b"file\0");
                    io::copy(&mut open_source_file(&path)?, &mut digest)?;
                } else {
                    return Err(invalid(format!("non-file source path: {}", path.display())));
                }
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .components()
                    .map(|c| c.as_os_str().to_str().unwrap())
                    .collect::<Vec<_>>()
                    .join("/");
                files.insert(format!("m/{relative}"), digest.finalize().into());
            }
        }
        Ok(())
    }
    let mut files = Inventory::new();
    walk(root, root, &mut files)?;
    Ok(files)
}

/// Report changes between inventories, or an incomplete list if the final scan failed.
pub fn send_changed_paths(
    before: &Inventory,
    after: Option<&Inventory>,
    mut send: impl FnMut(Frame) -> io::Result<()>,
) -> io::Result<bool> {
    let Some(after) = after else {
        send(Frame::ChangesEnd { complete: false })?;
        return Ok(false);
    };
    let changed = after
        .iter()
        .filter(|(path, hash)| before.get(*path) != Some(*hash))
        .map(|(path, _)| path);
    let deleted = before.keys().filter(|path| !after.contains_key(*path));

    // Inventoried path components exclude control characters, quotes and
    // backslashes, so JSON adds only quotes and separators to the UTF-8 names.
    const BATCH_BYTES: usize = MAX_FRAME_BYTES / 4;
    const FRAME_OVERHEAD: usize = 64;
    let mut paths = Vec::new();
    let mut batch_bytes = FRAME_OVERHEAD;
    let mut name_bytes = 0;
    let mut complete = true;
    for path in changed.chain(deleted) {
        let encoded_bytes = path.len() + 3;
        if path.len() > MAX_COLLECT_BYTES - name_bytes
            || encoded_bytes > BATCH_BYTES - FRAME_OVERHEAD
        {
            complete = false;
            break;
        }
        if encoded_bytes > BATCH_BYTES - batch_bytes {
            send(Frame::Changed {
                paths: std::mem::take(&mut paths),
            })?;
            batch_bytes = FRAME_OVERHEAD;
        }
        paths.push(path.clone());
        batch_bytes += encoded_bytes;
        name_bytes += path.len();
    }
    if !paths.is_empty() {
        send(Frame::Changed { paths })?;
    }
    send(Frame::ChangesEnd { complete })?;
    Ok(complete)
}

#[cfg(test)]
mod macos_profile_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn go_proxy_file_url_uses_absolute_drive_and_escapes_separators_in_goproxy() {
        use std::path::Path;
        assert_eq!(
            local_file_url(Path::new(r"D:\Go café,#%;!\user\.cargo\go-proxy")).unwrap(),
            "file:///D:/Go%20caf%C3%A9%2C%23%25%3B%21/user/.cargo/go-proxy"
        );
        assert!(local_file_url(Path::new(r"D:relative\go-proxy")).is_err());
        assert!(local_file_url(Path::new(r"\\remote\share\go-proxy")).is_err());
    }

    #[test]
    fn go_proxy_uses_only_a_real_directory() {
        use std::fs;
        let scratch = Scratch::new();
        let cargo_home = scratch.0.join("profile #1/.cargo");
        fs::create_dir_all(&cargo_home).unwrap();
        let proxy = cargo_home.join("go-proxy");
        assert_eq!(go_proxy(&cargo_home).unwrap(), "off");
        fs::write(&proxy, b"not a directory").unwrap();
        assert_eq!(go_proxy(&cargo_home).unwrap(), "off");
        fs::remove_file(&proxy).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&scratch.0, &proxy).unwrap();
            assert_eq!(go_proxy(&cargo_home).unwrap(), "off");
            fs::remove_file(&proxy).unwrap();
        }
        fs::create_dir(&proxy).unwrap();
        let proxy_url = go_proxy(&cargo_home).unwrap();
        assert!(proxy_url.ends_with("/profile%20%231/.cargo/go-proxy"));
        assert_eq!(
            url::Url::parse(&proxy_url).unwrap().to_file_path().unwrap(),
            proxy
        );
        #[cfg(windows)]
        {
            let command = Command {
                command: "go build ./...".into(),
                cwd: "/workspace".into(),
                workspace: "/workspace".into(),
                source_commit: String::new(),
                env: BTreeMap::from([("GoProxy".into(), "direct".into())]),
            };
            let (_, block) = environment::bash_launch(
                &command,
                cargo_home.parent().unwrap().to_str().unwrap(),
                BTreeMap::new(),
                r"C:\Program Files\Git\mingw64\bin",
                4,
                4,
                false,
            )
            .unwrap();
            assert_eq!(
                environment::parse_block(&block).unwrap()["GOPROXY"],
                proxy_url
            );
        }
    }

    #[test]
    fn non_cargo_workspace_needs_no_local_registry_config() {
        let scratch = Scratch::new();
        let cargo_home = scratch.0.join("profile/.cargo");
        std::fs::create_dir_all(&cargo_home).unwrap();
        let source_root = scratch.0.join("sources");
        let mut archive = tar::Builder::new(Vec::new());
        let script = b"printf started\n";
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(script.len() as u64);
        header.set_cksum();
        archive
            .append_data(&mut header, "m/workspace/run.sh", &script[..])
            .unwrap();
        let bytes = archive.into_inner().unwrap();
        unpack_tree(&mut Cursor::new(bytes), &source_root, &cargo_home).unwrap();

        rewrite_local_registry_config(&cargo_home).unwrap();

        let env = git_rewrite_environment(&cargo_home).unwrap();
        assert_eq!(env["GIT_CONFIG_COUNT"], "0");
        assert_eq!(env["GIT_ALLOW_PROTOCOL"], "file");
        assert_eq!(
            env["GIT_CONFIG_GLOBAL"],
            cargo_home.join("gitconfig").to_str().unwrap()
        );
        assert_eq!(
            command_with_git_cache(
                "sh run.sh",
                &cargo_home,
                &source_root,
                &inventory(&source_root).unwrap()
            )
            .unwrap(),
            "sh run.sh"
        );
        assert_eq!(
            std::fs::read(source_root.join("workspace/run.sh")).unwrap(),
            script
        );

        assert!(!cargo_home.join("config.toml").exists());
        // Absence is optional; an existing non-file is still invalid.
        std::fs::create_dir(cargo_home.join("config.toml")).unwrap();
        assert!(rewrite_local_registry_config(&cargo_home).is_err());
    }

    #[test]
    fn local_registry_config_is_rewritten_to_absolute_guest_cargo_home() {
        let scratch = Scratch::new();
        let cargo_home = scratch.0.join("profile/.cargo");
        let registry = cargo_home.join("local-registry");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(
            cargo_home.join("config.toml"),
            "[source.crates-io]\nreplace-with = \"motor-local\"\n\n[source.motor-local]\nlocal-registry = \"C:\\\\host\\\\staging\\\\cargo-home\\\\local-registry\"\n\n[net]\ngit-fetch-with-cli = true\n",
        )
        .unwrap();

        rewrite_local_registry_config(&cargo_home).unwrap();

        let config = std::fs::read_to_string(cargo_home.join("config.toml")).unwrap();
        let expected = registry
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        assert!(config.contains(&format!("local-registry = \"{expected}\"")));
        assert!(std::path::Path::new(&registry).is_absolute());
        assert!(!config.contains("C:\\\\host\\\\staging\\\\cargo-home\\\\local-registry"));
    }

    #[test]
    fn cache_timings_are_bounded_service_frames_not_command_output() {
        let frame = Frame::CacheMounted {
            timings: CacheTimings {
                disk_selection_ms: 17,
                ..Default::default()
            },
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame).unwrap();
        assert!(bytes.len() < 1024);
        assert_eq!(read_frame(&mut &bytes[..]).unwrap(), Some(frame.clone()));
        let mut protocol = Protocol::new("boot-a").unwrap();
        handshake(&mut protocol);
        protocol.accept(Peer::Agent, &frame).unwrap();
        assert_eq!(protocol.state(), State::ReceivingTree);
        assert!(
            protocol.accept(Peer::Agent, &frame).is_err(),
            "duplicate diagnostics must not extend setup indefinitely"
        );
        let mut protocol = Protocol::new("boot-a").unwrap();
        assert!(protocol.accept(Peer::Agent, &frame).is_err());
        let mut protocol = Protocol::new("boot-a").unwrap();
        handshake(&mut protocol);
        assert!(protocol.accept(Peer::Host, &frame).is_err());
    }

    #[test]
    fn native_cache_timings_have_a_distinct_field_and_protocol_generation() {
        let value = serde_json::to_value(CacheTimings::default()).unwrap();
        assert!(value["native_attributes_ms"].is_u64());
        assert_eq!(PROTOCOL_VERSION, 11);
    }

    #[test]
    fn windows_v8_agent_is_rejected_before_preparation() {
        let mut protocol = Protocol::new("boot-nonce").unwrap();
        let error = protocol
            .accept(
                Peer::Agent,
                &Frame::Hello {
                    version: 8,
                    nonce: "boot-nonce".into(),
                },
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported agent protocol version 8")
        );
    }

    #[test]
    fn cache_failure_is_a_bounded_terminal_pre_start_diagnostic() {
        use cache_steps::{CacheFailure, CacheStep};
        let frame = Frame::CacheFailed {
            failure: CacheFailure {
                step: CacheStep::DiskLayout,
                elapsed_ms: 3_000,
                message: "DiskLayout: device not ready (os error 21)".into(),
                completed: vec![],
            },
        };
        for tree_end in [false, true] {
            let mut protocol = Protocol::new("boot-a").unwrap();
            handshake(&mut protocol);
            if tree_end {
                protocol
                    .accept(Peer::Host, &Frame::TreeEnd { command: command() })
                    .unwrap();
            }
            protocol.accept(Peer::Agent, &frame).unwrap();
            assert_eq!(protocol.state(), State::Failed);
            assert!(protocol.accept(Peer::Host, &Frame::Start {}).is_err());
        }
        for case in 0..3 {
            let mut invalid_frame = frame.clone();
            if let Frame::CacheFailed { failure } = &mut invalid_frame {
                match case {
                    0 => failure.message = "x".repeat(1025),
                    1 => failure.message = "forged\nlog line".into(),
                    _ => {
                        failure.completed = vec![
                            cache_steps::StepTiming {
                                step: CacheStep::DiskOpen,
                                elapsed_ms: 0
                            };
                            33
                        ]
                    }
                }
            }
            let mut protocol = Protocol::new("boot-a").unwrap();
            handshake(&mut protocol);
            assert!(protocol.accept(Peer::Agent, &invalid_frame).is_err());
        }
    }

    #[test]
    fn cache_heartbeats_are_bounded_and_cannot_arrive_after_mount() {
        use cache_steps::CacheStep;
        let frame = Frame::CacheProgress {
            step: CacheStep::DiskLayout,
            elapsed_ms: 1_000,
        };
        let mut protocol = Protocol::new("boot-a").unwrap();
        handshake(&mut protocol);
        for _ in 0..64 {
            protocol.accept(Peer::Agent, &frame).unwrap();
        }
        assert!(protocol.accept(Peer::Agent, &frame).is_err());
        let mut protocol = Protocol::new("boot-a").unwrap();
        handshake(&mut protocol);
        protocol
            .accept(
                Peer::Agent,
                &Frame::CacheMounted {
                    timings: CacheTimings::default(),
                },
            )
            .unwrap();
        assert!(protocol.accept(Peer::Agent, &frame).is_err());
    }

    fn command() -> Command {
        Command {
            command: "cargo test --locked".into(),
            cwd: "/work/project".into(),
            workspace: "/work/project".into(),
            env: BTreeMap::new(),
            source_commit: "abc123".into(),
        }
    }
    fn hello() -> Frame {
        Frame::Hello {
            version: PROTOCOL_VERSION,
            nonce: "boot-a".into(),
        }
    }
    fn handshake(protocol: &mut Protocol) {
        for (peer, frame) in transcript().into_iter().take(3) {
            protocol.accept(peer, &frame).unwrap();
        }
    }

    #[test]
    fn clock_synchronization_is_required_before_preparation_or_command() {
        for forbidden in [Frame::Start {}, Frame::TreeEnd { command: command() }] {
            let mut protocol = Protocol::new("boot-a").unwrap();
            protocol.accept(Peer::Agent, &hello()).unwrap();
            assert!(protocol.accept(Peer::Host, &forbidden).is_err());
        }
        for reason in [
            clock::Refusal::ImplausibleTime,
            clock::Refusal::SetSystemTimeFailed,
        ] {
            let mut protocol = Protocol::new("boot-a").unwrap();
            protocol.accept(Peer::Agent, &hello()).unwrap();
            protocol
                .accept(Peer::Host, &Frame::SyncClock { unix_ms: 0 })
                .unwrap();
            protocol
                .accept(Peer::Agent, &Frame::ClockFailed { reason })
                .unwrap();
            assert_eq!(protocol.state(), State::Failed);
            assert!(
                protocol
                    .accept(Peer::Host, &Frame::TreeEnd { command: command() })
                    .is_err()
            );
            assert!(protocol.accept(Peer::Host, &Frame::Start {}).is_err());
        }
    }
    fn seal_frames() -> [(Peer, Frame); 2] {
        let identity = source_seal::Plan::default().identity();
        [
            (
                Peer::Host,
                Frame::SealSourceEnd {
                    identity: identity.clone(),
                    count: 0,
                },
            ),
            (Peer::Agent, Frame::SourceSealed { identity, count: 0 }),
        ]
    }
    fn seal(protocol: &mut Protocol) {
        for (peer, frame) in seal_frames() {
            protocol.accept(peer, &frame).unwrap();
        }
    }
    #[test]
    fn requested_returns_are_negotiated_before_start_and_bound_the_stream() {
        fn ready() -> Protocol {
            let mut protocol = Protocol::new("boot-a").unwrap();
            for (peer, frame) in transcript().into_iter().take(6) {
                protocol.accept(peer, &frame).unwrap();
            }
            protocol
        }
        let request = Frame::RequestReturns {
            request: returned::Request {
                paths: vec!["artifact".into()],
                max_bytes: 2,
            },
        };
        let mut protocol = ready();
        protocol.accept(Peer::Host, &request).unwrap();
        seal(&mut protocol);
        for (peer, frame) in [
            (Peer::Host, Frame::Start {}),
            (Peer::Agent, Frame::Started {}),
            (Peer::Agent, Frame::exit(0)),
            (Peer::Host, Frame::Collect {}),
            (Peer::Agent, Frame::ChangesEnd { complete: true }),
            (Peer::Host, Frame::CollectReturns {}),
            (Peer::Agent, Frame::ReturnChunk { bytes: vec![1, 2] }),
        ] {
            protocol.accept(peer, &frame).unwrap();
        }
        assert!(
            protocol
                .accept(Peer::Agent, &Frame::ReturnChunk { bytes: vec![3] })
                .is_err()
        );
        let mut protocol = ready();
        seal(&mut protocol);
        protocol.accept(Peer::Host, &Frame::Start {}).unwrap();
        assert!(
            protocol.accept(Peer::Host, &request).is_err(),
            "cap cannot change after Start"
        );
        let mut protocol = ready();
        protocol.accept(Peer::Host, &request).unwrap();
        assert!(
            protocol.accept(Peer::Host, &request).is_err(),
            "request cannot be replaced"
        );
        let mut protocol = ready();
        seal(&mut protocol);
        protocol.accept(Peer::Host, &Frame::Start {}).unwrap();
        protocol.accept(Peer::Agent, &Frame::Started {}).unwrap();
        protocol.accept(Peer::Agent, &Frame::exit(0)).unwrap();
        protocol.accept(Peer::Host, &Frame::Collect {}).unwrap();
        protocol
            .accept(Peer::Agent, &Frame::ChangesEnd { complete: true })
            .unwrap();
        assert!(
            protocol
                .accept(Peer::Host, &Frame::CollectReturns {})
                .is_err(),
            "no implicit default cap"
        );
    }

    #[test]
    fn requested_returns_discarded_chunks_still_spend_the_wire_allowance() {
        let mut protocol = Protocol::new("boot-a").unwrap();
        for (peer, frame) in transcript().into_iter().take(6) {
            protocol.accept(peer, &frame).unwrap();
        }
        for (peer, frame) in [
            (
                Peer::Host,
                Frame::RequestReturns {
                    request: returned::Request {
                        paths: vec!["one".into(), "two".into()],
                        max_bytes: 2,
                    },
                },
            ),
            seal_frames()[0].clone(),
            seal_frames()[1].clone(),
            (Peer::Host, Frame::Start {}),
            (Peer::Agent, Frame::Started {}),
            (Peer::Agent, Frame::exit(0)),
            (Peer::Host, Frame::Collect {}),
            (Peer::Agent, Frame::ChangesEnd { complete: false }),
            (Peer::Host, Frame::CollectReturns {}),
            (Peer::Agent, Frame::ReturnChunk { bytes: vec![1, 2] }),
            (
                Peer::Agent,
                Frame::ReturnFileEnd {
                    outcome: returned::Outcome::Failed {
                        cause: returned::Failure::ReadError,
                        size: Some(2),
                    },
                },
            ),
        ] {
            protocol.accept(peer, &frame).unwrap();
        }
        assert!(
            protocol
                .accept(Peer::Agent, &Frame::ReturnChunk { bytes: vec![3] })
                .is_err()
        );
        assert_eq!(protocol.state(), State::Failed);
        assert!(protocol.accept(Peer::Agent, &Frame::ReturnEnd {}).is_err());
    }
    fn transcript() -> Vec<(Peer, Frame)> {
        vec![
            (Peer::Agent, hello()),
            (
                Peer::Host,
                Frame::SyncClock {
                    unix_ms: 1_800_000_000_000,
                },
            ),
            (Peer::Agent, Frame::ClockSynchronized { correction_ms: 0 }),
            (
                Peer::Host,
                Frame::ReceiveTree {
                    bytes: vec![0, 255],
                },
            ),
            (Peer::Host, Frame::TreeEnd { command: command() }),
            (Peer::Agent, Frame::TreeReceived {}),
            seal_frames()[0].clone(),
            seal_frames()[1].clone(),
            (Peer::Host, Frame::Start {}),
            (Peer::Agent, Frame::Started {}),
            (
                Peer::Agent,
                Frame::Output {
                    stream: Stream::Stdout,
                    bytes: vec![0, 255],
                },
            ),
            (
                Peer::Agent,
                Frame::Output {
                    stream: Stream::Stderr,
                    bytes: vec![10],
                },
            ),
            (Peer::Agent, Frame::exit(0xc0000005)),
            (Peer::Host, Frame::Collect {}),
            (
                Peer::Agent,
                Frame::Changed {
                    paths: vec!["m/work/project/gone.rs".into()],
                },
            ),
            (Peer::Agent, Frame::ChangesEnd { complete: true }),
            (Peer::Host, Frame::Dismount {}),
            (Peer::Agent, Frame::Dismounted { clean: true }),
        ]
    }
    fn advance(protocol: &mut Protocol, count: usize) {
        for (peer, frame) in transcript().into_iter().take(count) {
            protocol.accept(peer, &frame).unwrap();
        }
    }

    #[test]
    fn roundtrip_and_full_width_exit_status() {
        for (_, frame) in transcript() {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &frame).unwrap();
            let expected_length = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
            assert_eq!(expected_length, bytes.len() - 4);
            assert_eq!(read_frame(&mut Cursor::new(bytes)).unwrap(), Some(frame));
        }
        for code in [0, 256, u32::MAX, 0xc0000005] {
            let frame = Frame::exit(code);
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &frame).unwrap();
            assert_eq!(read_frame(&mut &bytes[..]).unwrap(), Some(frame));
        }
    }

    #[test]
    fn oversized_length_is_rejected_before_payload_read_or_allocation() {
        struct HeaderOnly(Cursor<Vec<u8>>);
        impl Read for HeaderOnly {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                assert!(
                    self.0.position() < 4,
                    "oversized payload was read after its header"
                );
                self.0.read(buffer)
            }
        }
        for length in [0, MAX_FRAME_BYTES as u32 + 1, u32::MAX] {
            let error = read_frame(&mut HeaderOnly(Cursor::new(length.to_be_bytes().to_vec())))
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn exact_frame_cap_is_allowed_and_oversized_write_is_atomic() {
        let empty = serde_json::to_vec(&Frame::Hello {
            version: 1,
            nonce: String::new(),
        })
        .unwrap()
        .len();
        let frame = Frame::Hello {
            version: 1,
            nonce: "a".repeat(MAX_FRAME_BYTES - empty),
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame).unwrap();
        assert_eq!(bytes.len(), MAX_FRAME_BYTES + 4);
        assert_eq!(read_frame(&mut &bytes[..]).unwrap(), Some(frame));
        let mut bytes = vec![7];
        assert!(
            write_frame(
                &mut bytes,
                &Frame::Hello {
                    version: 1,
                    nonce: "a".repeat(MAX_FRAME_BYTES)
                }
            )
            .is_err()
        );
        assert_eq!(bytes, vec![7]);
    }

    #[test]
    fn eof_truncation_and_malformed_frames() {
        assert_eq!(read_frame(&mut &[][..]).unwrap(), None);
        for bytes in [vec![0], vec![0, 0, 0], vec![0, 0, 0, 2, b'{']] {
            assert_eq!(
                read_frame(&mut &bytes[..]).unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
        for json in [
            "{}",
            "null",
            "{\"kind\":\"unknown\"}",
            "{\"kind\":\"start\",\"extra\":1}",
            "{\"kind\":\"exit\",\"code\":4294967296}",
        ] {
            let mut bytes = (json.len() as u32).to_be_bytes().to_vec();
            bytes.extend(json.as_bytes());
            assert_eq!(
                read_frame(&mut &bytes[..]).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn stale_nonce_poisoned_session() {
        let mut protocol = Protocol::new("different-boot").unwrap();
        assert!(
            protocol
                .accept(Peer::Agent, &hello())
                .unwrap_err()
                .to_string()
                .contains("nonce")
        );
        assert_eq!(protocol.state(), State::Failed);
        assert!(
            protocol
                .accept(
                    Peer::Agent,
                    &Frame::Hello {
                        version: PROTOCOL_VERSION,
                        nonce: "different-boot".into()
                    }
                )
                .is_err()
        );
    }

    #[test]
    fn wrong_version_poisoned_session() {
        let mut protocol = Protocol::new("boot-a").unwrap();
        assert!(
            protocol
                .accept(
                    Peer::Agent,
                    &Frame::Hello {
                        version: PROTOCOL_VERSION + 1,
                        nonce: "boot-a".into()
                    }
                )
                .unwrap_err()
                .to_string()
                .contains("version")
        );
        assert_eq!(protocol.state(), State::Failed);
    }

    #[test]
    fn ordered_conversation_and_cancellation() {
        let mut host = Session::new(Peer::Host, "boot-a").unwrap();
        let mut agent = Session::new(Peer::Agent, "boot-a").unwrap();
        for (sender, frame) in transcript() {
            let (send, receive) = if sender == Peer::Host {
                (&mut host, &mut agent)
            } else {
                (&mut agent, &mut host)
            };
            let mut bytes = Vec::new();
            send.send(&mut bytes, &frame).unwrap();
            assert_eq!(receive.receive(&mut &bytes[..]).unwrap(), Some(frame));
            assert_eq!(host.state(), agent.state());
        }
        assert_eq!(host.state(), State::Complete);
        assert!(host.receive(&mut &[][..]).unwrap().is_none());
        let mut protocol = Protocol::new("boot-a").unwrap();
        advance(&mut protocol, 9);
        protocol.accept(Peer::Host, &Frame::Cancel {}).unwrap();
        protocol.accept(Peer::Agent, &Frame::Started {}).unwrap();
        protocol.accept(Peer::Host, &Frame::Cancel {}).unwrap();
        protocol.accept(Peer::Agent, &Frame::exit(1)).unwrap();
    }

    #[test]
    fn output_cannot_open_the_execution_gate() {
        let mut protocol = Protocol::new("boot-a").unwrap();
        advance(&mut protocol, 6);
        assert_eq!(protocol.state(), State::Ready);
        assert!(
            protocol
                .accept(
                    Peer::Agent,
                    &Frame::Output {
                        stream: Stream::Stdout,
                        bytes: vec![]
                    }
                )
                .is_err()
        );
        assert_eq!(protocol.state(), State::Failed);
    }

    #[test]
    fn message_order_and_direction_are_enforced_at_every_phase() {
        let messages = transcript();
        for (step, (sender, frame)) in messages.iter().enumerate() {
            let wrong_sender = if *sender == Peer::Host {
                Peer::Agent
            } else {
                Peer::Host
            };
            let mut protocol = Protocol::new("boot-a").unwrap();
            advance(&mut protocol, step);
            assert!(
                protocol.accept(wrong_sender, frame).is_err(),
                "direction at step {step}"
            );
            let mut protocol = Protocol::new("boot-a").unwrap();
            advance(&mut protocol, step);
            assert!(
                protocol.accept(Peer::Host, &Frame::Dismount {}).is_err() || step == 16,
                "early dismount at step {step}"
            );
        }
        for (count, sender, frame) in [
            (0, Peer::Host, Frame::Start {}),
            (2, Peer::Host, Frame::Start {}),
            (9, Peer::Agent, Frame::exit(0)),
            (
                13,
                Peer::Agent,
                Frame::Output {
                    stream: Stream::Stdout,
                    bytes: vec![],
                },
            ),
            (16, Peer::Host, Frame::Start {}),
            (18, Peer::Agent, hello()),
        ] {
            let mut protocol = Protocol::new("boot-a").unwrap();
            advance(&mut protocol, count);
            assert!(protocol.accept(sender, &frame).is_err());
        }
    }

    #[test]
    fn changed_names_bound_is_enforced_across_frames() {
        let mut protocol = Protocol::new("boot-a").unwrap();
        advance(&mut protocol, 14);
        let suffix = "é".repeat(125);
        for batch in 0..64 {
            let paths = (batch * 1024..(batch + 1) * 1024)
                .map(|index| format!("m/{index:04x}{suffix}"))
                .collect();
            protocol
                .accept(Peer::Agent, &Frame::Changed { paths })
                .unwrap();
        }
        assert_eq!(protocol.collected_bytes(), MAX_COLLECT_BYTES);
        let error = protocol
            .accept(
                Peer::Agent,
                &Frame::Changed {
                    paths: vec!["m/extra".into()],
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("changed paths exceed 16 MiB"));
        assert_eq!(protocol.state(), State::Failed);
    }

    #[test]
    fn unclean_dismount_fails_closed() {
        let mut protocol = Protocol::new("boot-a").unwrap();
        advance(&mut protocol, 17);
        assert!(
            protocol
                .accept(Peer::Agent, &Frame::Dismounted { clean: false })
                .is_err()
        );
    }

    #[test]
    fn change_list_refuses_bad_paths_and_duplicates_across_frames() {
        for path in [
            "m",
            "m/",
            "m/dir/",
            "m/../escape",
            "m/a\\b",
            "cargo-home/file",
            "m/CON",
            "m/work/project/gone.rs",
        ] {
            let mut protocol = Protocol::new("boot-a").unwrap();
            advance(&mut protocol, 15);
            assert!(
                protocol
                    .accept(
                        Peer::Agent,
                        &Frame::Changed {
                            paths: vec![path.into()]
                        }
                    )
                    .is_err(),
                "accepted {path:?}"
            );
            assert_eq!(protocol.state(), State::Failed);
        }
    }

    #[test]
    fn change_list_refuses_more_frames_after_changes_end() {
        for frame in [
            Frame::Changed {
                paths: vec!["m/extra".into()],
            },
            Frame::ChangesEnd { complete: false },
        ] {
            let mut protocol = Protocol::new("boot-a").unwrap();
            advance(&mut protocol, 16);
            assert!(protocol.accept(Peer::Agent, &frame).is_err());
            assert_eq!(protocol.state(), State::Failed);
        }
    }

    #[test]
    fn windows_returns_follow_changes_and_precede_dismount() {
        fn exited() -> Protocol {
            let mut protocol = Protocol::new("boot-a").unwrap();
            advance(&mut protocol, 6);
            protocol
                .accept(
                    Peer::Host,
                    &Frame::RequestReturns {
                        request: returned::Request {
                            paths: vec!["artifact".into()],
                            max_bytes: 4096,
                        },
                    },
                )
                .unwrap();
            for (peer, frame) in transcript().into_iter().skip(6).take(7) {
                protocol.accept(peer, &frame).unwrap();
            }
            protocol
        }

        assert!(
            exited()
                .accept(Peer::Host, &Frame::CollectReturns {})
                .is_err()
        );
        let mut protocol = exited();
        protocol.accept(Peer::Host, &Frame::Collect {}).unwrap();
        assert!(
            protocol
                .accept(Peer::Host, &Frame::CollectReturns {})
                .is_err()
        );

        let mut protocol = exited();
        for (peer, frame) in [
            (Peer::Host, Frame::Collect {}),
            (
                Peer::Agent,
                Frame::Changed {
                    paths: vec!["m/artifact".into()],
                },
            ),
            (Peer::Agent, Frame::ChangesEnd { complete: true }),
        ] {
            protocol.accept(peer, &frame).unwrap();
        }
        assert!(protocol.accept(Peer::Host, &Frame::Dismount {}).is_err());

        let mut protocol = exited();
        for (peer, frame) in [
            (Peer::Host, Frame::Collect {}),
            (Peer::Agent, Frame::ChangesEnd { complete: true }),
            (Peer::Host, Frame::CollectReturns {}),
            (
                Peer::Agent,
                Frame::ReturnFileEnd {
                    outcome: returned::Outcome::Failed {
                        cause: returned::Failure::ReadError,
                        size: None,
                    },
                },
            ),
            (Peer::Agent, Frame::ReturnEnd {}),
            (Peer::Host, Frame::Dismount {}),
            (Peer::Agent, Frame::Dismounted { clean: true }),
        ] {
            protocol.accept(peer, &frame).unwrap();
        }
        assert_eq!(protocol.state(), State::Complete);
    }

    #[test]
    fn session_eof_and_transport_errors_are_terminal() {
        let mut session = Session::new(Peer::Host, "boot-a").unwrap();
        assert!(session.receive(&mut &[][..]).is_err());
        assert_eq!(session.state(), State::Failed);
        let mut session = Session::new(Peer::Agent, "boot-a").unwrap();
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("broken"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert!(session.send(&mut Broken, &hello()).is_err());
        assert_eq!(session.state(), State::Failed);
    }

    #[test]
    fn every_invalid_windows_path_rule_is_refused() {
        for name in [
            "..", ".", "", "NUL", "con.rs", "COM1", "lpt9.txt", "COM¹", "x.", "x ", "x:y", "a\\b",
            "a/b", "\u{1}", "x<y", "x>y", "x\"y", "x|y", "x?y", "x*y",
        ] {
            assert!(validate_component(name).is_err(), "accepted {name:?}");
        }
        for name in ["nulled", "cargo-home", "auxiliary.rs", "COM10", "résumé.rs"] {
            validate_component(name).unwrap();
        }
        assert_eq!(
            mapped_cwd("/Users/me/project").unwrap(),
            "C:\\m\\Users\\me\\project"
        );
        for path in ["relative", "/a/../b", "/a//b", "/a/AUX.txt"] {
            assert!(mapped_cwd(path).is_err());
        }
        for path in ["/m/x", "m/../x", "other/x", "m/x\\y", "cargo-home/x:ads"] {
            assert!(validate_archive_path(path).is_err());
        }
    }

    fn base_environment() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("Path".into(), "C:\\Windows\\System32;C:\\Windows\\System32\\WindowsPowerShell\\v1.0;C:\\Windows;C:\\Users\\motor-job\\bin".into()),
            ("PATHEXT".into(), ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC".into()),
            ("APPDATA".into(), "C:\\Users\\motor-job\\AppData\\Roaming".into()),
            ("LOCALAPPDATA".into(), "C:\\Users\\motor-job\\AppData\\Local".into()),
            ("USERNAME".into(), "motor-job".into()),
            ("PSModulePath".into(), "%ProgramFiles%\\WindowsPowerShell\\Modules".into()),
        ])
    }

    #[test]
    fn standard_user_environment_survives_job_overrides() {
        let base = base_environment();
        let env = command()
            .environment(
                "C:\\Users\\motor-job",
                base.clone(),
                "C:\\Program Files\\Git\\ucrt64\\bin",
                4,
                4,
            )
            .unwrap();
        for (key, value) in base {
            if key != "Path" {
                assert_eq!(env[&key.to_uppercase()], value, "lost base variable {key}");
            }
        }
        assert_eq!(env["TEMP"], "C:\\Users\\motor-job\\AppData\\Local\\Temp");
        assert_eq!(env["TMP"], env["TEMP"]);
        assert_eq!(env["HOME"], "C:\\Users\\motor-job");
        assert_eq!(env["USERPROFILE"], env["HOME"]);
        assert!(!env.contains_key("HOMEDRIVE"));
        assert!(!env.contains_key("HOMEPATH"));
    }

    #[test]
    fn request_overrides_base_but_not_agent_owned_values() {
        let mut base = base_environment();
        base.insert("rust_test_threads".into(), "9".into());
        base.insert("TEMP".into(), "C:\\Windows\\Temp".into());
        let mut command = command();
        command.env = BTreeMap::from([
            ("RUST_TEST_THREADS".into(), "2".into()),
            ("CI".into(), "request-marker".into()),
            ("temp".into(), "C:\\untrusted".into()),
        ]);
        let env = command
            .environment(
                "C:\\Users\\motor-job",
                base,
                "C:\\Program Files\\Git\\ucrt64\\bin",
                4,
                4,
            )
            .unwrap();
        assert_eq!(env["RUST_TEST_THREADS"], "2");
        assert_eq!(env["CI"], "request-marker");
        assert_eq!(env["TEMP"], "C:\\Users\\motor-job\\AppData\\Local\\Temp");
        assert_eq!(env["CK_REMOTE_SOURCE_COMMIT"], command.source_commit);
    }

    #[test]
    fn defaults_only_fill_missing_merged_values_and_request_duplicates_are_rejected() {
        let mut base = base_environment();
        base.insert("CARGO_BUILD_JOBS".into(), "3".into());
        let mut command = command();
        let env = command
            .environment(
                "C:\\Users\\motor-job",
                base,
                "C:\\Program Files\\Git\\ucrt64\\bin",
                8,
                8,
            )
            .unwrap();
        assert_eq!(env["CARGO_BUILD_JOBS"], "3");
        assert_eq!(env["RUST_TEST_THREADS"], "8");
        assert_eq!(env["NEXTEST_TEST_THREADS"], "8");
        command.env = BTreeMap::from([
            ("RUST_TEST_THREADS".into(), "1".into()),
            ("rust_test_threads".into(), "2".into()),
        ]);
        assert!(
            command
                .environment(
                    "C:\\Users\\motor-job",
                    base_environment(),
                    "C:\\Program Files\\Git\\ucrt64\\bin",
                    4,
                    4,
                )
                .is_err()
        );
    }

    #[test]
    fn forced_environment_wins_case_insensitively_and_thread_counts_survive() {
        let mut command = command();
        command.env = BTreeMap::from([
            ("Cargo_Net_Offline".into(), "false".into()),
            ("path".into(), "bad".into()),
            ("rust_test_threads".into(), "1".into()),
        ]);
        let env = command
            .environment(
                "C:\\Users\\motor-job",
                base_environment(),
                "C:\\Program Files\\Git\\mingw64\\bin",
                4,
                4,
            )
            .unwrap();
        assert_eq!(env["CARGO_NET_OFFLINE"], "true");
        assert_eq!(env["RUST_TEST_THREADS"], "1");
        assert_eq!(env["CARGO_BUILD_JOBS"], "4");
        assert!(!env.contains_key("path"));
        assert!(env["PATH"].starts_with("C:\\rust\\cargo\\bin"));
        for directory in [
            "C:\\Windows\\System32",
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0",
            "C:\\Windows",
        ] {
            assert!(
                env["PATH"].split(';').any(|entry| entry == directory),
                "missing Windows tools directory {directory}: {}",
                env["PATH"]
            );
        }
    }

    #[test]
    fn job_path_has_powershell_7_before_windows_powershell() {
        let env = command()
            .environment(
                "C:\\Users\\motor-job",
                base_environment(),
                "C:\\Program Files\\Git\\mingw64\\bin",
                4,
                4,
            )
            .unwrap();
        let paths: Vec<_> = env["PATH"].split(';').collect();
        let pwsh = paths
            .iter()
            .position(|path| *path == "C:\\Program Files\\PowerShell\\7")
            .expect("PowerShell 7 must be available to the job user");
        let legacy = paths
            .iter()
            .position(|path| *path == "C:\\Windows\\System32\\WindowsPowerShell\\v1.0")
            .expect("Windows PowerShell 5.1 must remain available");
        assert!(pwsh < legacy);
    }

    #[test]
    fn job_target_dir_defaults_to_short_cache_mount() {
        let env = command()
            .environment(
                "C:\\Users\\motor-job",
                base_environment(),
                "C:\\Program Files\\Git\\mingw64\\bin",
                4,
                4,
            )
            .unwrap();
        assert_eq!(
            env.get("CARGO_TARGET_DIR").map(String::as_str),
            Some("C:\\t")
        );
    }

    #[test]
    fn caller_target_dir_wins_case_insensitively() {
        let mut command = command();
        assert_eq!(
            command
                .environment(
                    "C:\\Users\\motor-job",
                    base_environment(),
                    "C:\\Program Files\\Git\\mingw64\\bin",
                    4,
                    4,
                )
                .unwrap()
                .get("CARGO_TARGET_DIR")
                .map(String::as_str),
            Some("C:\\t")
        );
        for key in ["CARGO_TARGET_DIR", "cargo_target_dir", "Cargo_Target_Dir"] {
            command.env = BTreeMap::from([(key.into(), "C:\\custom-target".into())]);
            let env = command
                .environment(
                    "C:\\Users\\motor-job",
                    base_environment(),
                    "C:\\Program Files\\Git\\mingw64\\bin",
                    4,
                    4,
                )
                .unwrap();
            assert_eq!(env["CARGO_TARGET_DIR"], "C:\\custom-target");
            assert_eq!(
                env.keys()
                    .filter(|key| key.eq_ignore_ascii_case("CARGO_TARGET_DIR"))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn git_source_rewrite_fetches_from_the_packaged_bundle_mirror() {
        use std::{fs, process::Command as ProcessCommand};

        fn git(root: &std::path::Path, config: &std::path::Path, args: &[&str]) {
            let output = ProcessCommand::new("git")
                .current_dir(root)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", config)
                .env("GIT_AUTHOR_NAME", "Motor Test")
                .env("GIT_AUTHOR_EMAIL", "motor@example.invalid")
                .env("GIT_COMMITTER_NAME", "Motor Test")
                .env("GIT_COMMITTER_EMAIL", "motor@example.invalid")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let scratch = Scratch::new();
        let config = scratch.0.join("gitconfig");
        fs::write(&config, "").unwrap();
        let source = scratch.0.join("source");
        fs::create_dir_all(&source).unwrap();
        git(&source, &config, &["init", "--quiet"]);
        fs::write(source.join("dependency.txt"), "from bundled git source\n").unwrap();
        git(&source, &config, &["add", "dependency.txt"]);
        git(&source, &config, &["commit", "--quiet", "-m", "fixture"]);
        let bundle = scratch.0.join("dependency.bundle");
        git(
            &source,
            &config,
            &["bundle", "create", bundle.to_str().unwrap(), "--all"],
        );

        let cargo_home = scratch.0.join("cargo-home");
        let mirror = cargo_home.join("git-mirrors/0");
        fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        git(
            &scratch.0,
            &config,
            &[
                "clone",
                "--bare",
                bundle.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        );
        fs::write(cargo_home.join("gitconfig"), "").unwrap();
        fs::write(
            cargo_home.join("git-rewrites.json"),
            serde_json::to_vec(&serde_json::json!({"schema":1,"routes":[{
                "url":"https://example.invalid/dependency.git",
                "mirror":"git-mirrors/0"
            }]}))
            .unwrap(),
        )
        .unwrap();

        let env = git_rewrite_environment(&cargo_home).unwrap();
        assert_eq!(env["GIT_ALLOW_PROTOCOL"], "file");
        assert_eq!(env["GIT_CONFIG_COUNT"], "1");
        assert_eq!(
            env["GIT_CONFIG_VALUE_0"],
            "https://example.invalid/dependency.git"
        );
        let checkout = scratch.0.join("checkout");
        let output = ProcessCommand::new("git")
            .current_dir(&scratch.0)
            .env("GIT_CONFIG_NOSYSTEM", &env["GIT_CONFIG_NOSYSTEM"])
            .env("GIT_CONFIG_GLOBAL", &env["GIT_CONFIG_GLOBAL"])
            .env("GIT_ALLOW_PROTOCOL", &env["GIT_ALLOW_PROTOCOL"])
            .env("GIT_CONFIG_COUNT", &env["GIT_CONFIG_COUNT"])
            .env("GIT_CONFIG_KEY_0", &env["GIT_CONFIG_KEY_0"])
            .env("GIT_CONFIG_VALUE_0", &env["GIT_CONFIG_VALUE_0"])
            .args([
                "clone",
                "https://example.invalid/dependency.git",
                checkout.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git bundle rewrite: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(checkout.join("dependency.txt")).unwrap(),
            "from bundled git source\n"
        );
    }

    mod cargo_git_fetch {
        use super::*;
        use std::{fs, path::PathBuf};

        const PACKAGE: &str = "[package]\nname = 'patched'\nversion = '0.1.0'\n";

        struct Fixture {
            scratch: Scratch,
            source: PathBuf,
            cargo_home: PathBuf,
        }

        impl Fixture {
            fn new() -> Self {
                let scratch = Scratch::new();
                let source = scratch.0.join("sources");
                let cargo_home = scratch.0.join("cargo-home");
                fs::create_dir(&source).unwrap();
                // The command generator only needs one staged Git rewrite, not a real mirror.
                fs::create_dir_all(cargo_home.join("git-mirrors/0")).unwrap();
                fs::write(cargo_home.join("gitconfig"), "").unwrap();
                fs::write(
                    cargo_home.join("git-rewrites.json"),
                    r#"{"schema":1,"routes":[{"url":"https://dep.invalid/repo","mirror":"git-mirrors/0"}]}"#,
                )
                .unwrap();
                Self {
                    scratch,
                    source,
                    cargo_home,
                }
            }

            fn manifest(&self, directory: &str, text: impl AsRef<[u8]>, locked: bool) {
                let directory = self.source.join(directory);
                fs::create_dir_all(&directory).unwrap();
                fs::write(directory.join("Cargo.toml"), text).unwrap();
                if locked {
                    fs::write(directory.join("Cargo.lock"), "version = 4\n").unwrap();
                }
            }

            fn fetches(&self, directory: &str) -> bool {
                let script = command_with_git_cache(
                    "echo caller",
                    &self.cargo_home,
                    &self.source,
                    &inventory(&self.source).unwrap(),
                )
                .unwrap();
                let path = self.source.join(directory).join("Cargo.toml");
                let path = path.to_str().unwrap().replace('\\', "/");
                script.contains(&format!("--manifest-path '{path}'"))
            }
        }

        #[test]
        fn skips_patched_package_inside_enclosing_workspace() {
            let f = Fixture::new();
            f.manifest(
                "project",
                "[workspace] # root\n[patch.crates-io]\npatched = { path = 'vendor/patched' }\n",
                true,
            );
            f.manifest("project/vendor/patched", PACKAGE, true);

            assert!(!f.fetches("project/vendor/patched"));
        }

        #[test]
        fn fetches_nested_workspace_inside_enclosing_workspace() {
            let f = Fixture::new();
            f.manifest("project", "[workspace]\n", false);
            f.manifest("project/tools/own", "  [ workspace ]  \n", true);

            assert!(f.fetches("project/tools/own"));
        }

        #[test]
        fn fetches_nested_package_without_enclosing_workspace() {
            let f = Fixture::new();
            f.manifest("project", PACKAGE, false);
            f.manifest("project/tools/own", PACKAGE, true);

            assert!(f.fetches("project/tools/own"));
        }

        #[test]
        fn prepared_list_does_not_fetch_a_sibling_fixture_or_skipped_workspace() {
            let f = Fixture::new();
            for directory in [
                "project",
                "project/tools/skipped",
                "sibling/tests/doc-sample",
            ] {
                f.manifest(directory, "[workspace]\n", true);
            }
            fs::write(
                f.cargo_home.join(CARGO_FETCH_MANIFESTS),
                r#"["m/project/Cargo.toml"]"#,
            )
            .unwrap();

            assert!(f.fetches("project"));
            assert!(!f.fetches("sibling/tests/doc-sample"));
            assert!(!f.fetches("project/tools/skipped"));
        }

        #[test]
        fn cargo_home_archive_accepts_preparation_metadata_as_a_regular_file() {
            let f = Fixture::new();
            let metadata = b"[]";
            let mut tar = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(metadata.len() as u64);
            tar.append_data(
                &mut header,
                format!("cargo-home/{CARGO_FETCH_MANIFESTS}"),
                &metadata[..],
            )
            .unwrap();

            unpack_tree(
                &mut Cursor::new(tar.into_inner().unwrap()),
                &f.source,
                &f.cargo_home,
            )
            .unwrap();
            assert_eq!(
                fs::read(f.cargo_home.join(CARGO_FETCH_MANIFESTS)).unwrap(),
                metadata
            );
        }

        #[test]
        fn always_fetches_source_root_manifest() {
            let f = Fixture::new();
            fs::write(f.scratch.0.join("Cargo.toml"), "[workspace]\n").unwrap();
            f.manifest("", PACKAGE, true);

            assert!(f.fetches(""));
        }

        #[cfg(unix)]
        #[test]
        fn failed_fetch_keeps_the_error_warning_and_caller_output() {
            let f = Fixture::new();
            f.manifest("", "[invalid", true);
            let script = command_with_git_cache(
                "echo caller; echo diagnostic >&2; exit 23",
                &f.cargo_home,
                &f.source,
                &inventory(&f.source).unwrap(),
            )
            .unwrap();
            let output = std::process::Command::new("bash")
                .args(["-c", &script])
                .current_dir(&f.source)
                .env("CARGO_HOME", &f.cargo_home)
                .env("CARGO_TERM_COLOR", "never")
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(23));
            assert_eq!(output.stdout, b"caller\n");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("Cargo.toml"), "{stderr}");
            assert!(
                stderr.ends_with("warning: Git cache preparation failed\ndiagnostic\n"),
                "{stderr}"
            );
        }

        #[test]
        fn keeps_best_effort_fetch_when_manifest_is_not_utf8() {
            let f = Fixture::new();
            f.manifest("project", "[workspace]\n", false);
            f.manifest("project/vendor/patched", [0xff], true);

            assert!(f.fetches("project/vendor/patched"));
        }

        #[test]
        fn does_not_treat_multiline_description_as_workspace() {
            let f = Fixture::new();
            f.manifest(
                "project",
                format!("{PACKAGE}description = '''\n[workspace]\n'''\n"),
                false,
            );
            f.manifest("project/tools/own", PACKAGE, true);

            assert!(f.fetches("project/tools/own"));
        }

        #[cfg(unix)]
        #[test]
        fn does_not_read_enclosing_manifest_through_symlink() {
            let f = Fixture::new();
            let outside = f.scratch.0.join("Cargo.toml");
            fs::write(&outside, "[workspace]\n").unwrap();
            f.manifest("project/vendor/patched", PACKAGE, true);
            std::os::unix::fs::symlink(outside, f.source.join("project/Cargo.toml")).unwrap();

            assert!(f.fetches("project/vendor/patched"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn tagged_git_mirror_reaches_cargo_build_offline_locked() {
        use std::{fs, process::Command as ProcessCommand};

        let scratch = Scratch::new();
        let source = scratch.0.join("dependency");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(
            source.join("Cargo.toml"),
            "[package]\nname='tagged-dep'\nversion='1.0.11'\nedition='2021'\n",
        )
        .unwrap();
        fs::write(source.join("src/lib.rs"), "pub fn value() -> u8 { 11 }\n").unwrap();
        let git = |args: &[&str]| {
            let output = ProcessCommand::new("git")
                .current_dir(&source)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@invalid",
            "commit",
            "-qm",
            "dependency",
        ]);
        git(&["tag", "1.0.11"]);
        let rev = git(&["rev-parse", "HEAD"]);
        let cargo_home = scratch.0.join("cargo-home");
        fs::create_dir_all(cargo_home.join("git-mirrors")).unwrap();
        let mirror = cargo_home.join("git-mirrors/0");
        git(&[
            "clone",
            "--bare",
            "--no-local",
            source.to_str().unwrap(),
            mirror.to_str().unwrap(),
        ]);
        fs::write(cargo_home.join("gitconfig"), "[core]\nsymlinks=false\n").unwrap();
        fs::write(
            cargo_home.join("config.toml"),
            "[net]\ngit-fetch-with-cli=true\n",
        )
        .unwrap();
        let url = "https://dep.invalid/tagged-dep";
        fs::write(
            cargo_home.join("git-rewrites.json"),
            serde_json::to_vec(
                &serde_json::json!({"schema":1,"routes":[{"url":url,"mirror":"git-mirrors/0"}]}),
            )
            .unwrap(),
        )
        .unwrap();
        let sources = scratch.0.join("sources with ' quote");
        let workspace = sources.join("workspace");
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::write(workspace.join("Cargo.toml"), format!("[package]\nname='offline-root'\nversion='0.1.0'\nedition='2021'\n[dependencies]\ntagged-dep={{git='{url}',tag='1.0.11'}}\n")).unwrap();
        fs::write(
            workspace.join("src/lib.rs"),
            "pub fn value() -> u8 { tagged_dep::value() }\n",
        )
        .unwrap();
        let lock = format!(
            "version=4\n[[package]]\nname='offline-root'\nversion='0.1.0'\ndependencies=['tagged-dep']\n[[package]]\nname='tagged-dep'\nversion='1.0.11'\nsource='git+{url}?tag=1.0.11#{rev}'\n"
        );
        fs::write(workspace.join("Cargo.lock"), &lock).unwrap();
        assert!(!cargo_home.join("git/db").exists());
        let script = command_with_git_cache(
            "echo 'caller starts' >&2; test \"$CARGO_NET_OFFLINE\" = true && cargo build --offline --locked",
            &cargo_home,
            &sources,
            &inventory(&sources).unwrap(),
        )
        .unwrap();
        let output = ProcessCommand::new("bash")
            .arg("-c")
            .arg(script)
            .current_dir(&workspace)
            .envs(git_rewrite_environment(&cargo_home).unwrap())
            .env("CARGO_HOME", &cargo_home)
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO_TERM_COLOR", "never")
            .env("CARGO_TARGET_DIR", scratch.0.join("target"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "offline build: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(workspace.join("Cargo.lock")).unwrap(),
            lock
        );
        assert!(cargo_home.join("git/db").is_dir());
        assert!(cargo_home.join("git/checkouts").is_dir());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.starts_with("caller starts\n"), "{stderr}");
        assert!(stderr.contains("Compiling offline-root"), "{stderr}");
    }

    #[test]
    fn job_git_rewrite_urls_accept_runner_schemes_and_refuse_passwords() {
        // The guest rewrite is only an identifier: accept the same schemes as
        // the runner, including an ssh username such as `git@`.
        for url in [
            "https://example.invalid/dependency.git",
            "http://example.invalid/dependency.git",
            "ssh://git@example.invalid/dependency.git",
            "ssh://example.invalid/dependency.git",
            "git://example.invalid/dependency.git",
            "https://user@example.invalid/dependency.git",
        ] {
            assert!(
                job_git_rewrite_url_allowed(url),
                "job rewrite refused bundled source: {url}"
            );
        }
        for url in [
            "file:///tmp/dependency.git",
            "git@example.invalid:dependency.git",
            "https://user:secret@example.invalid/dependency.git",
            "ssh://user:secret@example.invalid/dependency.git",
            "https://example.invalid/dependency\u{7}.git",
        ] {
            assert!(
                !job_git_rewrite_url_allowed(url),
                "job rewrite accepted forbidden source: {url:?}"
            );
        }
    }

    #[test]
    fn cache_grant_requires_exact_explicit_inheritable_job_modify_ace() {
        let job_sid = vec![1, 1, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0];
        let exact = CacheAce {
            allow: true,
            mask: 0x0013_01bf,
            flags: 0x03,
            sid: job_sid.clone(),
        };
        assert!(!cache_has_modify_grant(&[], &job_sid));
        assert!(cache_has_modify_grant(
            std::slice::from_ref(&exact),
            &job_sid
        ));
        for changed in [
            CacheAce {
                allow: false,
                ..exact.clone()
            },
            CacheAce {
                mask: 0x001f_01ff,
                ..exact.clone()
            },
            CacheAce {
                mask: 0x0012_0089,
                ..exact.clone()
            },
            CacheAce {
                flags: 0x01,
                ..exact.clone()
            },
            CacheAce {
                flags: 0x02,
                ..exact.clone()
            },
            CacheAce {
                flags: 0x0b,
                ..exact.clone()
            },
            CacheAce {
                flags: 0x13,
                ..exact.clone()
            },
            CacheAce {
                flags: 0x07,
                ..exact.clone()
            },
            CacheAce {
                sid: vec![1, 1, 0, 0, 0, 0, 0, 5, 22, 0, 0, 0],
                ..exact.clone()
            },
        ] {
            assert!(
                !cache_has_modify_grant(std::slice::from_ref(&changed), &job_sid),
                "accepted {changed:?}"
            );
            assert!(cache_has_modify_grant(&[changed, exact.clone()], &job_sid));
        }
    }

    fn archive(members: &[(&str, tar::EntryType)]) -> Cursor<Vec<u8>> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, kind) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(if kind.is_file() { 1 } else { 0 });
            header.set_mode(0o644);
            header.set_entry_type(*kind);
            // Raw names let this fixture exercise paths the tar builder normally rejects.
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            builder
                .append(&header, if kind.is_file() { &b"x"[..] } else { &[][..] })
                .unwrap();
        }
        Cursor::new(builder.into_inner().unwrap())
    }

    #[test]
    fn tar_safety_checks_paths_links_duplicates_and_parent_case_collisions() {
        for members in [
            vec![("m/a", tar::EntryType::Symlink)],
            vec![("m/a", tar::EntryType::Link)],
            vec![("m/../outside", tar::EntryType::Regular)],
            vec![("/m/a", tar::EntryType::Regular)],
            vec![("other/a", tar::EntryType::Regular)],
            vec![
                ("m/a/x", tar::EntryType::Regular),
                ("m/A/y", tar::EntryType::Regular),
            ],
            vec![
                ("m/a", tar::EntryType::Regular),
                ("m/a", tar::EntryType::Regular),
            ],
        ] {
            assert!(
                validate_tree(&mut archive(&members)).is_err(),
                "accepted {members:?}"
            );
        }
        validate_tree(&mut archive(&[
            ("m/a", tar::EntryType::Regular),
            ("cargo-home/registry/index/a", tar::EntryType::Regular),
        ]))
        .unwrap();
    }

    #[test]
    fn deadlines_are_anchored_reset_only_for_chunks_and_allow_silent_commands() {
        let mut bounds = Bounds::new(100);
        bounds.check(120_099).unwrap();
        assert_eq!(
            bounds.check(120_100).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(bounds.enter(Phase::Hello, 101).is_err());
        for phase in [Phase::Transfer, Phase::Collect] {
            let mut bounds = Bounds::new(0);
            bounds.enter(phase, 1_000).unwrap();
            bounds.received(60_999).unwrap();
            assert_eq!(bounds.deadline_ms(), Some(120_999));
            assert!(bounds.received(120_999).is_err());
        }
        for phase in [
            Phase::StartAcknowledgement,
            Phase::Dismount,
            Phase::UnitExit,
        ] {
            let mut bounds = Bounds::new(0);
            bounds.enter(phase, 1_000).unwrap();
            bounds.received(60_000).unwrap();
            assert_eq!(bounds.deadline_ms(), Some(61_000));
            assert!(bounds.check(61_000).is_err());
        }
        let mut bounds = Bounds::new(0);
        bounds.enter(Phase::Running, 1_000).unwrap();
        bounds.check(u64::MAX).unwrap();
        assert_eq!(bounds.deadline_ms(), None);
    }

    #[test]
    fn change_list_stops_at_name_limit_and_bounds_each_frame() {
        let suffix = "é".repeat(125);
        let after = (0..=65536)
            .map(|index| (format!("m/{index:05x}{suffix}"), [0; 32]))
            .collect::<Inventory>();
        let mut bytes = 0;
        let mut chunks = 0;
        let mut ends = Vec::new();
        let complete = send_changed_paths(&Inventory::new(), Some(&after), |frame| {
            assert!(ends.is_empty());
            let mut wire = Vec::new();
            write_frame(&mut wire, &frame)?;
            assert!(wire.len() < MAX_FRAME_BYTES / 2);
            match frame {
                Frame::Changed { paths } => {
                    chunks += 1;
                    bytes += paths.iter().map(String::len).sum::<usize>();
                    assert!(bytes <= MAX_COLLECT_BYTES);
                }
                Frame::ChangesEnd { complete } => ends.push(complete),
                other => panic!("unexpected frame: {other:?}"),
            }
            Ok(())
        })
        .unwrap();
        assert!(chunks > 1);
        assert!(bytes > MAX_COLLECT_BYTES - 258);
        assert_eq!(ends, [false]);
        assert!(!complete);
    }

    #[test]
    fn failed_change_scan_sends_only_incomplete_end_and_propagates_channel_error() {
        let mut frames = Vec::new();
        assert!(
            !send_changed_paths(&Inventory::new(), None, |frame| {
                frames.push(frame);
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(frames, [Frame::ChangesEnd { complete: false }]);
        let error = send_changed_paths(&Inventory::new(), None, |_| {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[cfg(unix)]
    #[test]
    fn extraction_and_inventory_never_follow_symlinks() {
        let scratch = Scratch::new();
        let outside = scratch.0.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let source = scratch.0.join("m");
        let home = scratch.0.join("cargo-home");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::os::unix::fs::symlink(&outside, source.join("escape")).unwrap();
        assert!(
            unpack_tree(
                &mut archive(&[("m/escape/touched", tar::EntryType::Regular)]),
                &source,
                &home
            )
            .is_err()
        );
        assert!(!outside.join("touched").exists());
        assert_eq!(inventory(&source).unwrap().len(), 1);
        assert!(inventory(&source.join("escape")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn change_list_names_file_directory_and_dangling_links_without_targets() {
        use std::os::unix::fs::symlink;
        let scratch = Scratch::new();
        let source = scratch.0.join("m");
        let outside = scratch.0.join("outside");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret"), "outside target bytes").unwrap();
        let links = [
            ("file", outside.join("secret")),
            ("directory", outside.clone()),
            ("dangling", outside.join("absent")),
            ("unc", std::path::PathBuf::from(r"\\server\share\absent")),
        ];
        for (name, target) in &links {
            symlink(target, source.join(name)).unwrap();
        }
        assert!(open_source_file(&source.join("file")).is_err());
        assert!(source_directory(&source.join("directory")).is_err());
        let before = inventory(&source).unwrap();
        let mut frames = Vec::new();
        send_changed_paths(&Inventory::new(), Some(&before), |frame| {
            frames.push(frame);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            frames,
            [
                Frame::Changed {
                    paths: ["m/dangling", "m/directory", "m/file", "m/unc"]
                        .map(str::to_owned)
                        .into()
                },
                Frame::ChangesEnd { complete: true },
            ]
        );
        std::fs::write(outside.join("secret"), "changed target bytes").unwrap();
        assert_eq!(inventory(&source).unwrap(), before);
        std::fs::remove_file(source.join("file")).unwrap();
        std::fs::write(
            source.join("file"),
            outside.join("secret").to_str().unwrap(),
        )
        .unwrap();
        assert_ne!(inventory(&source).unwrap()["m/file"], before["m/file"]);
    }

    #[cfg(windows)]
    #[test]
    fn change_list_names_junction_without_walking_its_target() {
        let scratch = cortexkit_test_support::ScratchDir::new("windows-change-names");
        let source = scratch.path().join("source");
        let outside = scratch.path().join("outside");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("canary"), b"not in the source").unwrap();
        for name in ["junction", "TaRgEt"] {
            let output = std::process::Command::new("cmd.exe")
                .args(["/c", "mklink", "/J"])
                .arg(source.join(name))
                .arg(&outside)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        let after = inventory(&source).unwrap();
        let mut frames = Vec::new();
        assert!(
            send_changed_paths(&Inventory::new(), Some(&after), |frame| {
                frames.push(frame);
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(
            frames,
            [
                Frame::Changed {
                    paths: vec!["m/junction".into()]
                },
                Frame::ChangesEnd { complete: true },
            ]
        );
    }

    pub(super) struct Scratch(pub(super) std::path::PathBuf);
    impl Scratch {
        pub(super) fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target/test-scratch")
                .join(format!(
                    "{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn change_list_includes_new_large_modified_and_deleted_sources() {
        let scratch = Scratch::new();
        let source = scratch.0.join("m");
        let home = scratch.0.join("cargo-home");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&home).unwrap();
        unpack_tree(
            &mut archive(&[
                ("m/work/project/a.rs", tar::EntryType::Regular),
                ("m/work/project/gone.rs", tar::EntryType::Regular),
                ("m/work/project/unchanged.rs", tar::EntryType::Regular),
                ("cargo-home/registry/index/a", tar::EntryType::Regular),
            ]),
            &source,
            &home,
        )
        .unwrap();
        let before = inventory(&source).unwrap();
        std::fs::write(source.join("work/project/a.rs"), "changed").unwrap();
        std::fs::remove_file(source.join("work/project/gone.rs")).unwrap();
        std::fs::write(
            source.join("work/project/new.bin"),
            vec![1; 24 * 1024 * 1024],
        )
        .unwrap();
        std::fs::create_dir(source.join("work/project/empty")).unwrap();
        std::fs::create_dir(source.join("work/project/target")).unwrap();
        std::fs::write(source.join("work/project/target/ignored"), "artifact").unwrap();
        let mut frames = Vec::new();
        assert!(
            send_changed_paths(&before, Some(&inventory(&source).unwrap()), |frame| {
                frames.push(frame);
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(
            frames,
            [
                Frame::Changed {
                    paths: [
                        "m/work/project/a.rs",
                        "m/work/project/new.bin",
                        "m/work/project/gone.rs"
                    ]
                    .map(str::to_owned)
                    .into()
                },
                Frame::ChangesEnd { complete: true },
            ]
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Hello,
    Transfer,
    BunPreparation,
    StartAcknowledgement,
    Running,
    Collect,
    Dismount,
    UnitExit,
    Finished,
}

pub const HELLO_TIMEOUT_MS: u64 = 120_000;
pub const REPLY_TIMEOUT_MS: u64 = 60_000;

/// Host-side deadlines use a monotonic clock supplied by the caller. A fake
/// clock can exercise stalled peers without sleeping or booting a VM.
#[derive(Debug)]
pub struct Bounds {
    phase: Phase,
    deadline_ms: Option<u64>,
}
impl Bounds {
    pub fn new(unit_started_ms: u64) -> Self {
        Self {
            phase: Phase::Hello,
            deadline_ms: Some(unit_started_ms.saturating_add(HELLO_TIMEOUT_MS)),
        }
    }
    pub fn enter(&mut self, phase: Phase, now_ms: u64) -> io::Result<()> {
        self.check(now_ms)?;
        if phase == Phase::Hello {
            return Err(invalid("hello deadline is anchored to the unit start"));
        }
        self.phase = phase;
        self.deadline_ms = match phase {
            Phase::Running | Phase::Finished => None,
            // Offline extraction/installation is a bounded preparation phase,
            // not transport inactivity. Guest messages cannot extend this budget.
            Phase::BunPreparation => Some(now_ms.saturating_add(600_000)),
            _ => Some(now_ms.saturating_add(REPLY_TIMEOUT_MS)),
        };
        Ok(())
    }
    pub fn received(&mut self, now_ms: u64) -> io::Result<()> {
        self.check(now_ms)?;
        if matches!(self.phase, Phase::Transfer | Phase::Collect) {
            self.deadline_ms = Some(now_ms.saturating_add(REPLY_TIMEOUT_MS));
        }
        Ok(())
    }
    pub fn check(&self, now_ms: u64) -> io::Result<()> {
        if self.deadline_ms.is_some_and(|deadline| now_ms >= deadline) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("agent deadline exceeded in {:?}", self.phase),
            ));
        }
        Ok(())
    }
    pub fn deadline_ms(&self) -> Option<u64> {
        self.deadline_ms
    }
}
