//! `ck motor run` / `attach`: submit or reattach through the subc daemon, stream
//! output and exit with the job's exit code. It lets a script with no agent behind
//! it (a deploy gate, for example) use the build server.
//!
//! The `ck` launcher reaches this as `ck-motor run ...`: it finds `ck-motor`
//! in the CortexKit bin folder, checks that `ck-motor --ck-domain` prints one
//! headline line, and runs it with the words after `ck motor`. The daemon
//! attests this process as `Principal::Direct`, which ck-motor admits only
//! while its `admit_direct_exec` switch is on. Remote job exit codes are passed
//! through to the caller; submission or transport failures exit unsuccessfully.
use crate::{
    config::DEFAULT_DIRECT_EXEC_MAX_TIMEOUT_SECS,
    local_files::{canonicalize, from_git},
    module::direct_timeout_refusal,
};
use motor_protocol::{
    AttachRequest, CancelRequest, JobStatusReply, Killed, Outcome, OutputStream, RunRequest,
    StreamRecord, TerminalRecord, Uuid,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use subc_client_rs::{
    async_trait, CallError, CallOptions, ConsumerOptions, RouteHandle, SubcConsumer,
    SubscribeOptions,
};
use subc_protocol::{BindIdentity, RouteTarget};
use tokio::{
    sync::{mpsc, Mutex},
    time::Instant,
};

mod build_text;
mod cancel_any;
mod commands;
mod console;
mod env_names;
mod files_copied;
pub mod first;
mod job_id;
mod last_pipe;
pub mod list;
mod operator;
mod output_incomplete;
pub use commands::{dispatch, parse_launch_args, unexpected_args, Command, LaunchArgs};
use commands::{has_help, unknown_option, OptionKey};
use queue_display::{linux_lease_wait, QueueDisplay};
#[cfg(test)]
use secret_files::{default_secret_path, sweep_default_secrets, JOB_SECRET_RETENTION};
use secret_files::{existing_default_secret_directory, prepare_default_secret_directory};
pub use secret_files::{prepare_default_secret_directory_under, SecretFile};

mod queue_display;
#[cfg(test)]
mod queue_tests;
mod reattach;
#[cfg(test)]
mod reattach_tests;
mod records;
#[cfg(test)]
mod return_tests;
mod returned_files;
mod secret_files;
#[cfg(test)]
mod wsl_tests;

/// Nothing ran: the request was refused before the command started (by
/// ck-motor, the runner or the daemon), or it could not be submitted.
pub const EXIT_REFUSED: u8 = 200;
/// The job may have run, but its outcome never arrived: the connection was
/// lost, or the stream ended without a terminal record. The job ID is printed.
pub const EXIT_UNKNOWN: u8 = 201;
/// The runner stopped the command at its timeout.
pub const EXIT_TIMEOUT: u8 = 202;
/// The job was cancelled, by Ctrl-C or SIGTERM here or by another caller.
pub const EXIT_CANCELLED: u8 = 203;
/// The request could not be built on this machine (bad arguments or a local
/// problem such as the checkout or git); nothing was submitted. Retrying without
/// a change will not help.
pub const EXIT_USAGE: u8 = 204;
/// A command exited with 0, but requested files did not reach their destinations
/// or the runner reported missing Linux job output.
pub const EXIT_OUTPUT_INCOMPLETE: u8 = 205;

/// The timeout sent when `--timeout` is omitted. Every job from this command
/// has one, so a disconnected caller cannot leave an unbounded job behind.
pub const DEFAULT_TIMEOUT_SECS: u64 = 3600;

/// The line `ck` shows for this domain in its help. `ck` requires exactly one
/// line on stdout and exit status 0 from `ck-motor --ck-domain`.
pub const HEADLINE: &str = "run a command on the remote build server (ck motor run --help)";

const RUN_DETAILS: &str = "\
Runs COMMAND on the remote build server against a snapshot of the git checkout
that contains --cwd (default: the current directory), and streams its stdout
and stderr here as they arrive.

At the Balanced safety level, Linux jobs have internet access by default.
Check network_routing and linux_jobs_online_by_default with `ck config show motor`.
Windows and macOS jobs are always offline.

Source files in the snapshot are read-only by default. Write generated output
to a new file, or use --return-path with the file's absolute path to make it
writable in the job and bring the result back to this computer.

Nothing is inherited from this shell. With --env, ck-motor forwards only build
variables (RUST_*, CARGO_*, NEXTEST_*, CI, NO_COLOR, ...), plus RUSTUP_TOOLCHAIN
(no other RUSTUP_*). Names containing TOKEN, SECRET, PASSWORD, KEY or CREDENTIAL
are not forwarded. An unsupported name stops the run before upload. Do not put
secrets in the command or in files sent to the server.

With --hosted, if the lease can't be granted or connected, the job is refused
(exit 200). If the broker is not configured, the exit status is 204.
--record-file captures Accepted, Started, Output and Terminal without route credentials.

One word after -- is passed verbatim to bash -c on the runner:
  ck motor run -- 'cargo test 2>&1 | tail -n 20'
The exit code of a pipe is the one of its last part. If it is 0 but another part
of the command's last pipe failed, a line at the end gives the code of each part.
Two or more words are an argv: joined with spaces, with POSIX single-quoting
to preserve each word. Only nonempty words made of [A-Za-z0-9_@%+=:,./-]
are left unquoted. Shell syntax inside an argument stays inside that argument:
  ck motor run -- sh -c 'cargo test -p x 2>&1 | grep FAILED'

Exit status: the command's own exit code; 128+N when a signal N killed it;
200 refused before start (nothing ran); 201 outcome unknown or connection lost
(the job ID is printed); 202 timeout; 203 cancelled; 204 request could not be
built locally (bad arguments or a local problem such as the checkout or git),
nothing submitted; retrying without a change will not help;
205 the command exited with 0 but a requested file did not reach its destination,
or the runner reported missing Linux job output. Check its effects before running it again.

Ctrl-C or SIGTERM cancels the job and waits for its outcome; a second one stops
waiting. If the route closes, run tries to reattach for up to 10 minutes without
resubmitting the job. The job keeps running until it ends or its timeout stops it.
Save the one-time job ID printed on stderr and the secret file path, or use
--secret-file. By default, the secret is saved in ck-motor's private data
directory and only its path is printed; `ck motor attach JOB_ID` finds it there.
An explicit --secret-file overrides that location. Reconnect with `ck motor attach JOB_ID`,
or use `ck motor attach JOB_ID --secret-file PATH`. Keep one connection per job,
and run parallel jobs from separate checkouts: the runner runs one job per
workspace at a time.";

/// What `ck motor run` was asked to do.
#[derive(Debug, PartialEq, Eq)]
// Parsed once per CLI invocation; boxing the only data-bearing variant adds
// an allocation without reducing a collection or long-lived object's size.
#[allow(clippy::large_enum_variant)]
pub enum Invocation {
    Help,
    Run(RunArgs),
}

const CANCEL_DETAILS: &str = "\
Uses the saved default secret for JOB_ID when available, otherwise reads one
line of stdin; --secret-file PATH selects an explicit secret file. A job started
with --secret-file has its secret only in that file, so pass the same path.
Secrets are never accepted as arguments or from environment variables.

By default, run from the job's submitting checkout, or pass --force to skip the
checkout check. A different or unknown checkout is refused with exit status 204.

Asks ck-motor to stop the job. Its acknowledgement means the cancel is durable;
it does not wait for the job to end. The result is printed as one line:
  cancelled
  already finished: OUTCOME
  refused: REASON
Exit status: 0 when the job is cancelled or had already ended (including
refused before start), 201 when the cancel may not have reached ck-motor and the
job's fate is unknown, 200 when ck-motor refuses the cancel (with --force, an
unknown job ID and a wrong secret look the same), 204 for bad arguments, when
no secret is found, or when the checkout cannot be matched.

The job's reattach secret file is kept, so `ck motor attach JOB_ID` can still
read the job's final output.

JOB_ID may also be the first 13 characters, as `ck motor list` shows them.

With --any, cancel ends a build that something else on this computer started, in
any state, without its secret and from any folder. Whoever waits for the build is
told that `ck motor cancel --any` ended it. It prints one line with the project,
the folder and what the build was doing:
  cancelled: PROJECT (FOLDER), was STATE for TIME
  already finished: PROJECT (FOLDER), OUTCOME
Exit status with --any: 0 when the build is cancelled or had already ended, 200
when it can't be (the reason is on stderr), 204 for bad arguments or when a
worker's shell runs it.";

#[derive(Debug, PartialEq, Eq)]
pub struct CancelArgs {
    pub job_id: Uuid,
    pub secret_file: Option<PathBuf>,
    pub force: bool,
}

pub fn parse_cancel_args(args: &[String]) -> Result<Option<CancelArgs>, String> {
    if has_help(args, Command::Cancel) {
        return Ok(None);
    }
    let mut job_id = None;
    let mut secret_file = None;
    let mut force = false;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let (option, inline) = split_option(word);
        match Command::Cancel.option(option).map(|spec| spec.key) {
            Some(OptionKey::Force) if !force && inline.is_none() => force = true,
            Some(OptionKey::SecretFile) if secret_file.is_none() => {
                secret_file = Some(secret_path(inline, &mut words)?);
            }
            _ if job_id.is_none() && word.parse::<Uuid>().is_ok() => {
                job_id = word.parse().ok();
            }
            _ if word.starts_with('-') => return Err(unknown_option(word)),
            // An unrecognized positional argument may be a misplaced secret.
            _ => {
                return Err(format!(
                    "cancel accepts only JOB_ID or at least its first 13 characters, --force and --secret-file PATH{}",
                    operator::any_hint()
                ))
            }
        }
    }
    Ok(Some(CancelArgs {
        job_id: job_id.ok_or("cancel needs a job ID or at least its first 13 characters")?,
        secret_file,
        force,
    }))
}

fn split_option(word: &str) -> (&str, Option<&str>) {
    match word.split_once('=') {
        Some((name, value)) if name.starts_with("--") => (name, Some(value)),
        _ => (word, None),
    }
}

fn secret_path<'a>(
    inline: Option<&'a str>,
    words: &mut std::slice::Iter<'a, String>,
) -> Result<PathBuf, String> {
    if let Some(path) = inline {
        return Ok(path.into());
    }
    words
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| "--secret-file needs a path".into())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RunArgs {
    pub vcpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub net: bool,
    pub platform: Option<motor_protocol::Platform>,
    pub siblings: Vec<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub timeout: u64,
    pub queue_wait_limit_s: Option<u64>,
    pub cwd: Option<PathBuf>,
    pub command: Vec<String>,
    pub secret_file: Option<PathBuf>,
    pub record_file: Option<PathBuf>,
    pub return_paths: Vec<String>,
    pub return_max_bytes: Option<u64>,
    pub allow_spill: bool,
    pub hosted: bool,
    pub boat_only: bool,
    pub placement: Option<motor_lease::Placement>,
}

/// Parse the words after `ck motor run`. An option takes its value as the
/// next word or after `=`. The command starts after a mandatory `--`.
pub fn parse_args(args: &[String]) -> Result<Invocation, String> {
    parse_args_checked(args, &crate::wsl::Checks::default())
}

fn parse_args_checked(args: &[String], wsl: &crate::wsl::Checks) -> Result<Invocation, String> {
    if has_help(args, Command::Run) {
        return Ok(Invocation::Help);
    }
    let mut parsed = RunArgs {
        timeout: DEFAULT_TIMEOUT_SECS,
        ..RunArgs::default()
    };
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            parsed.command = words.cloned().collect();
            if parsed.command.iter().all(|word| word.trim().is_empty()) {
                return Err("no command after --".into());
            }
            if parsed.hosted && parsed.allow_spill {
                return Err("--hosted and --allow-spill cannot be combined".into());
            }
            if parsed.placement.is_some() {
                if parsed.hosted || parsed.boat_only || parsed.allow_spill {
                    return Err("--placement cannot be combined with --hosted, --boat-only, or --allow-spill".into());
                }
                if !matches!(
                    parsed.platform,
                    None | Some(motor_protocol::Platform::Linux)
                ) {
                    return Err("--placement requires a Linux job".into());
                }
            }
            if parsed.boat_only {
                if parsed.net {
                    return Err(
                        "--boat-only requires a network-free job; --net is not spill-eligible"
                            .into(),
                    );
                }
                if parsed.timeout > crate::hosted::BOAT_MAX_TIMEOUT_S {
                    return Err(
                        "--boat-only timeout exceeds ck-motor's spill-eligible timeout limit"
                            .into(),
                    );
                }
                if !matches!(
                    parsed.platform,
                    None | Some(motor_protocol::Platform::Linux)
                ) {
                    return Err("--boat-only requires a Linux job".into());
                }
            }
            if parsed.allow_spill {
                match parsed.platform {
                    Some(motor_protocol::Platform::Macos) => {
                        return Err("--platform macos cannot be combined with --allow-spill".into())
                    }
                    Some(motor_protocol::Platform::Windows) => {
                        return Err(
                            "--platform windows cannot be combined with --allow-spill".into()
                        )
                    }
                    _ => {}
                }
            }
            // Return-path validation canonicalizes Git paths. Defer it for a
            // WSL drive checkout so build_request reports the checkout refusal
            // before any path is canonicalized by return-path validation.
            if parsed.return_paths.is_empty() || supplied_wsl_refusal(&parsed, wsl).is_none() {
                validate_return_args(&parsed)?;
            }
            return Ok(Invocation::Run(parsed));
        }
        let (name, inline) = split_option(word);
        let Some(option) = Command::Run.option(name) else {
            return Err(if word.starts_with('-') {
                unknown_option(word)
            } else {
                format!("unexpected {word:?}; put the command after --")
            });
        };
        if option.value.is_none() {
            if inline.is_some() {
                return Err(format!("{name} does not take a value"));
            }
            match option.key {
                OptionKey::Net => parsed.net = true,
                OptionKey::AllowSpill => parsed.allow_spill = true,
                OptionKey::Hosted => parsed.hosted = true,
                OptionKey::BoatOnly => parsed.boat_only = true,
                _ => unreachable!("not a run switch"),
            }
            continue;
        }
        let value = match inline {
            Some(value) => value.to_owned(),
            None => words
                .next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))?,
        };
        match option.key {
            OptionKey::Placement => {
                parsed.placement = Some(
                    crate::hosted::parse_placement(&value)
                        .map_err(|message| format!("--placement: {message}"))?,
                );
            }
            OptionKey::Platform => {
                parsed.platform = Some(match value.as_str() {
                    "linux" => motor_protocol::Platform::Linux,
                    "windows" => motor_protocol::Platform::Windows,
                    "macos" => motor_protocol::Platform::Macos,
                    _ => {
                        return Err(format!(
                            "--platform needs linux, windows or macos, got {value:?}"
                        ))
                    }
                });
            }
            OptionKey::Vcpus => {
                parsed.vcpus = Some(
                    value
                        .parse()
                        .ok()
                        .filter(|vcpus| *vcpus > 0)
                        .ok_or_else(|| {
                            format!("--vcpus needs a positive integer, got {value:?}")
                        })?,
                )
            }
            OptionKey::Timeout => {
                parsed.timeout = value
                    .parse()
                    .ok()
                    .filter(|seconds| *seconds > 0)
                    .ok_or_else(|| {
                        format!("--timeout needs a positive number of seconds, got {value:?}")
                    })?
            }
            OptionKey::QueueWait => {
                parsed.queue_wait_limit_s = Some(
                    value
                        .parse()
                        .ok()
                        .filter(|seconds| *seconds > 0)
                        .ok_or_else(|| {
                            format!(
                                "--queue-wait needs a positive number of seconds, got {value:?}"
                            )
                        })?,
                )
            }
            OptionKey::Memory => {
                parsed.memory_mib = Some(
                    value
                        .parse::<u64>()
                        .ok()
                        .filter(|gib| *gib > 0)
                        .and_then(|gib| gib.checked_mul(1024))
                        .ok_or_else(|| {
                            format!("--memory needs a positive integer in GiB, got {value:?}")
                        })?,
                )
            }
            OptionKey::Sibling => parsed.siblings.push(PathBuf::from(value)),
            OptionKey::Cwd => parsed.cwd = Some(PathBuf::from(value)),
            OptionKey::SecretFile => parsed.secret_file = Some(PathBuf::from(value)),
            OptionKey::RecordFile => parsed.record_file = Some(PathBuf::from(value)),
            OptionKey::ReturnPath => parsed.return_paths.push(value),
            OptionKey::ReturnMaxBytes => {
                parsed.return_max_bytes = Some(value.parse().map_err(|_| {
                    format!("--return-max-bytes needs a nonnegative integer, got {value:?}")
                })?)
            }
            OptionKey::Env => {
                let (key, val) = value
                    .split_once('=')
                    .filter(|(key, _)| !key.is_empty())
                    .ok_or_else(|| format!("--env needs NAME=VALUE, got {value:?}"))?;
                parsed.env.insert(key.into(), val.into());
            }
            _ => unreachable!("not a run option with a value"),
        }
    }
    Err("missing -- before the command".into())
}

fn workspace_root(cwd: Option<&Path>) -> Result<PathBuf, String> {
    let cwd = cwd.map(Path::to_path_buf).map_or_else(
        || std::env::current_dir().map_err(|error| format!("current directory: {error}")),
        Ok,
    )?;
    let root = crate::snapshot::git_path(
        &cwd,
        &["rev-parse", "--path-format=absolute", "--show-toplevel"],
    )
    .map_err(|error| format!("{} is not in a git checkout: {error}", cwd.display()))?;
    canonical(&root, "workspace")
}

fn validate_return_args(args: &RunArgs) -> Result<(), String> {
    for path in &args.return_paths {
        if path.len() > 4096 {
            return Err(format!("--return-path {path:?} exceeds 4096 bytes"));
        }
        if !Path::new(path).is_absolute() {
            let hint = if path.starts_with('$') {
                "; a shell variable inside single quotes isn't expanded"
            } else {
                ""
            };
            return Err(format!(
                "--return-path {path:?} must be an absolute workspace file{hint}"
            ));
        }
    }
    if !args.return_paths.is_empty() {
        let root = workspace_root(args.cwd.as_deref())?;
        for path in &args.return_paths {
            returned_files::relative_path(&root, Path::new(path)).map_err(|_| {
                format!(
                    "--return-path {path:?} must be inside workspace {}",
                    root.display()
                )
            })?;
        }
    }
    if args.return_paths.len() > 64 {
        return Err("--return-path accepts at most 64 paths".into());
    }
    if args
        .return_max_bytes
        .is_some_and(|cap| cap > cortexkit_exec_remote_types::RETURN_LARGE_MAX_BYTES_CAP)
    {
        return Err("--return-max-bytes exceeds the 134217728 byte cap".into());
    }
    Ok(())
}

fn return_cap(args: &RunArgs) -> u64 {
    args.return_max_bytes
        .unwrap_or(if args.return_paths.is_empty() {
            motor_protocol::RETURN_MAX_BYTES
        } else {
            cortexkit_exec_remote_types::RETURN_CHUNKED_MAX_BYTES_CAP
        })
}

const ATTACH_DETAILS: &str = "\
Uses the saved default secret for JOB_ID when available, otherwise reads one
line of stdin; --secret-file PATH selects an explicit secret file. A job started
with --secret-file has its secret only in that file, so pass the same path.
With no secret found, nothing is sent and the exit status is 204.
JOB_ID may also be the first 13 characters, as `ck motor list` shows them.
Secrets are never accepted as arguments or from environment variables.
`ck motor cancel JOB_ID` uses the same lookup to stop a job that is still running.
Replays output from the start, then streams until the job ends. --status prints
the current state and outcome as JSON on stdout without streaming or fetching
files (exit 0 while running), and checkout: PATH on stderr (checkout: unknown if not saved).
Both wait up to 60 seconds for ck-motor if its capability is temporarily absent.
For streamed output, the terminal exit statuses and interrupt behavior are the same as `ck motor run`.
205 the command exited with 0 but a requested file did not reach its destination,
or the runner reported missing Linux job output. Check its effects before running it again.";

#[derive(Debug, PartialEq, Eq)]
pub struct AttachArgs {
    pub job_id: Uuid,
    pub secret_file: Option<PathBuf>,
    pub status: bool,
}

pub fn parse_attach_args(args: &[String]) -> Result<Option<AttachArgs>, String> {
    if has_help(args, Command::Attach) {
        return Ok(None);
    }
    if let Some(word) = args.first().filter(|word| word.starts_with('-')) {
        return Err(unknown_option(word));
    }
    let mut parsed = AttachArgs {
        job_id: args
            .first()
            .and_then(|id| id.parse().ok())
            .ok_or("attach needs a job ID or at least its first 13 characters")?,
        secret_file: None,
        status: false,
    };
    let mut words = args[1..].iter();
    while let Some(word) = words.next() {
        let (option, inline) = split_option(word);
        match Command::Attach.option(option).map(|spec| spec.key) {
            Some(OptionKey::Status) if !parsed.status && inline.is_none() => parsed.status = true,
            Some(OptionKey::SecretFile) if parsed.secret_file.is_none() => {
                parsed.secret_file = Some(secret_path(inline, &mut words)?);
            }
            _ if word.starts_with('-') => return Err(unknown_option(word)),
            // An unrecognized positional argument may be a misplaced secret.
            _ => return Err("attach accepts only JOB_ID, --secret-file PATH and --status".into()),
        }
    }
    Ok(Some(parsed))
}

fn read_secret(reader: impl Read) -> String {
    let mut bytes = Vec::new();
    let mut reader = std::io::BufReader::new(reader.take(67));
    if reader.read_until(b'\n', &mut bytes).is_err() {
        return String::new();
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    String::from_utf8(bytes).unwrap_or_default()
}

/// The command line the runner hands to `bash -c`: one word is a verbatim shell
/// command; multiple words are an argv, joined with shell quoting as needed.
/// Only nonempty words made of `[A-Za-z0-9_@%+=:,./-]` are left unquoted;
/// other words use POSIX single quotes, escaping each `'` as `'\''`.
/// For example, `sh -c 'a | b'` preserves `a | b` as one argument to `sh`.
pub fn command_line(words: &[String]) -> String {
    if let [command] = words {
        return command.clone();
    }
    words
        .iter()
        .map(|word| {
            if !word.is_empty()
                && word
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte))
            {
                word.clone()
            } else {
                format!("'{}'", word.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build the `exec.run` request. The workspace is the git checkout that
/// contains the working directory and the repository root is that checkout's
/// main checkout, as AFT keys them; ck-motor validates both again.
pub fn build_request(args: &RunArgs) -> Result<RunRequest, String> {
    build_request_checked(args, &crate::wsl::Checks::default())
}

fn supplied_wsl_refusal(args: &RunArgs, wsl: &crate::wsl::Checks) -> Option<String> {
    let cwd = args.cwd.clone().or_else(|| std::env::current_dir().ok());
    wsl.refusal(
        cwd.iter()
            .chain(args.siblings.iter())
            .map(|path| path.as_path()),
    )
}

// Names controlled by the Linux runner after caller environment variables.
const RUNNER_OWNED_ENV: &[&str] = &[
    "HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "CARGO_NET_OFFLINE",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TMP",
    "TEMP",
    "PATH",
];

/// Windows ignores upper and lower case in the names of environment variables.
fn is_runner_owned_env(name: &str) -> bool {
    RUNNER_OWNED_ENV
        .iter()
        .any(|owned| name.eq_ignore_ascii_case(owned))
}

fn build_request_checked(args: &RunArgs, wsl: &crate::wsl::Checks) -> Result<RunRequest, String> {
    // Explicit CLI flags are intentional overrides, unlike an agent's full
    // environment. Refuse ignored overrides before reading or submitting sources.
    if let Some(name) = args.env.keys().find(|name| !crate::allowed_env(name)) {
        return Err(env_names::refusal(name));
    }
    if let Some(name) = args.env.keys().find(|name| is_runner_owned_env(name)) {
        if name == "CARGO_NET_OFFLINE" {
            return Err("the Linux runner controls CARGO_NET_OFFLINE: offline jobs get true, and online jobs leave it unset so the project's Cargo configuration applies; set it inside the command to override Cargo's setting".into());
        }
        return Err(format!("{name} is set by the runner"));
    }
    if let Some(message) = supplied_wsl_refusal(args, wsl) {
        return Err(message);
    }
    validate_return_args(args)?;
    let cwd = match &args.cwd {
        Some(cwd) => cwd.clone(),
        None => std::env::current_dir().map_err(|e| format!("current directory: {e}"))?,
    };
    let cwd = canonical(&cwd, "--cwd")?;
    let git_path = |path: &Path, flag: &str| {
        crate::snapshot::git_path(path, &["rev-parse", "--path-format=absolute", flag]).map_err(
            |e| {
                format!(
                    "{} is not in a git checkout: {}",
                    path.display(),
                    e.to_string().trim()
                )
            },
        )
    };
    let workspace = workspace_root(Some(&cwd))?;
    let common = canonical(&git_path(&workspace, "--git-common-dir")?, "git common dir")?;
    let dir = canonical(&git_path(&workspace, "--git-dir")?, "git dir")?;
    let repository_root = if dir == common {
        workspace.clone()
    } else {
        let cannot_identify_main = || {
            format!(
                "cannot identify the main checkout of this linked worktree (Git common directory {}); run from the main checkout if it uses a separate Git directory",
                common.display()
            )
        };
        let list = crate::snapshot::output_bytes(crate::snapshot::command(&workspace).args([
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ]))
        .map_err(|error| format!("{}: {error}", cannot_identify_main()))?;
        // Git lists the main checkout first, but with separate metadata it can
        // print the metadata directory instead. Verify the candidate from inside it.
        list.split(|&byte| byte == 0)
            .next()
            .and_then(|entry| entry.strip_prefix(b"worktree "))
            .map(from_git)
            .filter(|root| root.is_absolute())
            .and_then(|root| canonicalize(root).ok())
            .filter(|root| {
                let resolved = |flag| {
                    git_path(root, flag)
                        .ok()
                        .and_then(|path| canonicalize(path).ok())
                };
                resolved("--show-toplevel").as_ref() == Some(root)
                    && resolved("--git-dir").as_ref() == Some(&common)
            })
            .ok_or_else(cannot_identify_main)?
    };
    let mut request = RunRequest::new(
        text(&workspace)?,
        text(&repository_root)?,
        text(&cwd)?,
        command_line(&args.command),
    )
    .with_env(args.env.clone())
    .with_timeout(args.timeout)
    .with_return_paths(crate::caller_paths::CALLER.returned(&text(&workspace)?, &args.return_paths))
    .with_return_chunked(
        !args.return_paths.is_empty() || return_cap(args) > motor_protocol::RETURN_MAX_BYTES,
    )
    .with_return_max_bytes(return_cap(args))
    .with_siblings(
        args.siblings
            .iter()
            .map(|path| canonical(path, "--sibling").and_then(|path| text(&path)))
            .collect::<Result<_, _>>()?,
    );
    if let Some(vcpus) = args.vcpus {
        request = request.with_weight_hint(vcpus);
    }
    if let Some(memory_mib) = args.memory_mib {
        request = request.with_memory_mib(memory_mib);
    }
    if let Some(queue_wait_limit_s) = args.queue_wait_limit_s {
        request = request.with_queue_wait_limit_s(queue_wait_limit_s);
    }
    if args.net {
        request = request.with_network(motor_protocol::Network::Outbound);
    }
    if let Some(platform) = &args.platform {
        request = request.with_platform(platform.clone());
    }
    Ok(request)
}

fn canonical(path: &Path, what: &str) -> Result<PathBuf, String> {
    canonicalize(path).map_err(|e| format!("{what} {}: {e}", path.display()))
}

fn text(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{} is not UTF-8", path.display()))
}

/// Why a submitted stream ended before its terminal record arrived.
#[derive(Debug)]
pub struct StreamFailure {
    /// The module's error code, when ck-motor answered with an error.
    pub code: Option<String>,
    pub message: String,
}

/// Why a request could not be submitted, or might have been.
#[derive(Debug)]
pub enum SubmitError {
    /// Nothing reached ck-motor, or ck-motor refused it before creating a job.
    NotSent(String),
    /// No module currently claims exec-remote/v1; a placement may be restarting.
    CapabilityUnavailable(String),
    /// The request may have reached ck-motor; its fate is unknown.
    Unknown(String),
}

const CAPABILITY_WAIT: Duration = Duration::from_secs(60);

async fn wait_for_motor<T, F, Fut>(mut call: F, err: &mut dyn Write) -> Result<T, SubmitError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, SubmitError>>,
{
    let deadline = Instant::now() + CAPABILITY_WAIT;
    let mut announced = false;
    wait_for_motor_until(&mut call, err, deadline, &mut announced).await
}

async fn wait_for_motor_until<T, F, Fut>(
    mut call: F,
    err: &mut dyn Write,
    deadline: Instant,
    announced: &mut bool,
) -> Result<T, SubmitError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, SubmitError>>,
{
    let mut delay = Duration::from_millis(100);
    let mut unavailable = None;
    loop {
        if Instant::now() >= deadline {
            return Err(unavailable
                .unwrap_or_else(|| SubmitError::Unknown("timed out waiting for ck-motor".into())));
        }
        match tokio::time::timeout_at(deadline, call()).await {
            Ok(Err(SubmitError::CapabilityUnavailable(message))) => {
                if !*announced {
                    let _ = writeln!(err, "ck motor: waiting for ck-motor (up to 60 s)");
                    *announced = true;
                }
                unavailable = Some(SubmitError::CapabilityUnavailable(message));
            }
            Ok(result) => return result,
            Err(_) => {
                return Err(unavailable.unwrap_or_else(|| {
                    SubmitError::Unknown("timed out waiting for ck-motor".into())
                }));
            }
        }
        tokio::time::sleep_until(deadline.min(Instant::now() + delay)).await;
        if Instant::now() >= deadline {
            return Err(unavailable.expect("capability refusal before backoff"));
        }
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

/// The calls `ck motor run` makes on its ck-motor route. The production one
/// is [`SubcClient`]; tests drive the same [`drive`] loop over another.
// async_trait marks each boxed future #[must_use] on top of the future's own.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait ExecClient: Send + Sync {
    /// Current checkout, matched against the job's checkout before cancellation
    /// and used to resolve returned files when attachment metadata is missing.
    fn local_workspace(&self) -> Option<&Path> {
        None
    }
    /// Whether this submission is a gate job that did not opt in to overflow.
    fn offer_gate_spill(&self) -> bool {
        false
    }
    /// Start `exec.run`. Records arrive as the serialized `StreamRecord`
    /// bodies ck-motor emits.
    async fn run(&self, request: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError>;
    async fn attach(
        &self,
        job_id: Uuid,
        secret: &str,
    ) -> Result<Box<dyn RecordStream>, SubmitError>;
    /// [`Self::attach`] without the records below `from_seq`, which the caller has
    /// had already. A client that can't ask for less starts from the beginning.
    async fn attach_from(
        &self,
        job_id: Uuid,
        secret: &str,
        _from_seq: u64,
    ) -> Result<Box<dyn RecordStream>, SubmitError> {
        self.attach(job_id, secret).await
    }
    async fn status(&self, job_id: Uuid, secret: &str) -> Result<JobStatusReply, SubmitError>;
    /// Keep additive status members when displaying the module's JSON reply.
    async fn status_json(
        &self,
        job_id: Uuid,
        secret: &str,
    ) -> Result<serde_json::Value, SubmitError> {
        serde_json::to_value(self.status(job_id, secret).await?)
            .map_err(|_| SubmitError::Unknown("unreadable job status".into()))
    }
    /// Send `exec.cancel`. Its reply is only an acknowledgement; the job's
    /// terminal still arrives on its run stream.
    async fn cancel(&self, job_id: Uuid, secret: Option<&str>) -> Result<(), String>;
}

// async_trait marks each boxed future #[must_use] on top of the future's own.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait RecordStream: Send {
    /// The next record body; `Ok(None)` when the stream ended cleanly.
    async fn next(&mut self) -> Result<Option<Vec<u8>>, StreamFailure>;
}

/// ck-motor answers these before it creates a job, so seeing one before any
/// record proves nothing ran.
const REFUSED_BEFORE_JOB: &[&str] = &[
    "boat_only_ineligible",
    "motor_route_not_admitted",
    "motor_op_not_permitted_for_principal",
];

/// Run one job to its end: write its output to `out`/`err` as it arrives and
/// return the exit status described in `ck motor run --help`. Each message on `interrupts`
/// is a Ctrl-C or SIGTERM: the first cancels the job (as soon as its ID is
/// known) and keeps waiting for the terminal, the second stops waiting.
pub async fn drive<C: ExecClient + ?Sized>(
    client: &C,
    request: &RunRequest,
    out: &mut dyn Write,
    err: &mut dyn Write,
    interrupts: &mut mpsc::Receiver<()>,
) -> u8 {
    drive_run(client, request, None, out, err, interrupts).await
}

pub async fn drive_run<C: ExecClient + ?Sized>(
    client: &C,
    request: &RunRequest,
    secret_file: Option<SecretFile>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    interrupts: &mut mpsc::Receiver<()>,
) -> u8 {
    drive_run_recorded(client, request, secret_file, None, out, err, interrupts).await
}

async fn drive_run_recorded<C: ExecClient + ?Sized>(
    client: &C,
    request: &RunRequest,
    secret_file: Option<SecretFile>,
    records: Option<records::Capture>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    interrupts: &mut mpsc::Receiver<()>,
) -> u8 {
    let default_secret_directory = if secret_file.is_none() {
        match prepare_default_secret_directory() {
            Ok(directory) => Some(directory),
            Err(error) => {
                let _ = writeln!(err, "ck motor run: cannot create secret file: {error}");
                return EXIT_USAGE;
            }
        }
    } else {
        None
    };
    drive_run_with_secret_directory(
        client,
        request,
        (secret_file, records),
        default_secret_directory,
        out,
        err,
        interrupts,
    )
    .await
}

async fn drive_run_with_secret_directory<C: ExecClient + ?Sized>(
    client: &C,
    request: &RunRequest,
    files: (Option<SecretFile>, Option<records::Capture>),
    default_secret_directory: Option<PathBuf>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    interrupts: &mut mpsc::Receiver<()>,
) -> u8 {
    let workspace = PathBuf::from(&request.workspace_key);
    let before = if request.return_paths.is_empty() {
        returned_files::Before::new()
    } else {
        let (root, paths) = (workspace.clone(), request.return_paths.clone());
        tokio::task::spawn_blocking(move || returned_files::before(&root, &paths))
            .await
            .unwrap_or_default()
    };
    let stream = match client.run(request).await {
        Ok(stream) => stream,
        Err(SubmitError::NotSent(message) | SubmitError::CapabilityUnavailable(message)) => {
            let _ = writeln!(err, "ck motor run: refused before start: {message}");
            return EXIT_REFUSED;
        }
        Err(SubmitError::Unknown(message)) => {
            let _ = writeln!(
                err,
                "ck motor run: outcome unknown: {message}; the job ID was never received"
            );
            return EXIT_UNKNOWN;
        }
    };
    consume(
        client,
        stream,
        Session {
            returns: returned_files::Returns::new(
                Some(workspace),
                Some(request.return_paths.clone()),
                request
                    .return_max_bytes
                    .unwrap_or(cortexkit_exec_remote_types::RETURN_CHUNKED_MAX_BYTES_CAP),
            )
            .with_before(before),
            files_copied: Some(files_copied::notice(request)),
            job_id: None,
            secret: None,
            secret_file: files.0,
            records: files.1,
            secret_for_attach: None,
            default_secret_directory,
            default_secret_file: None,
            initial_recovery: None,
            cancel: false,
            attach_secret_path: None,
        },
        out,
        err,
        interrupts,
    )
    .await
}

struct Session {
    records: Option<records::Capture>,
    returns: returned_files::Returns,
    /// What to say once the job's files are copied; a run says it only once.
    files_copied: Option<&'static str>,
    job_id: Option<Uuid>,
    secret: Option<String>,
    secret_file: Option<SecretFile>,
    /// The secret from the attach stream's `direct_job_secret` record. Only a
    /// reattach stream carries it, and it supersedes a typed-in secret.
    secret_for_attach: Option<String>,
    default_secret_directory: Option<PathBuf>,
    default_secret_file: Option<PathBuf>,
    initial_recovery: Option<reattach::Wait>,
    /// Ctrl-C was pressed before the stream was there.
    cancel: bool,
    attach_secret_path: Option<PathBuf>,
}

impl Session {
    fn reattach_hint(&self, job_id: Option<Uuid>, name: &str, err: &mut dyn Write) {
        let path = self.attach_secret_path.as_deref().or_else(|| {
            self.secret_file
                .as_ref()
                .filter(|file| !file.is_default)
                .map(|file| file.path.as_path())
        });
        reattach_hint(job_id, path, name, err);
    }
}

/// Reattach, typing in the secret through `stdin` when no default file exists.
pub async fn drive_attach_with_stdin<C: ExecClient + ?Sized>(
    client: &C,
    args: &AttachArgs,
    stdin: impl Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
    interrupts: &mut mpsc::Receiver<()>,
) -> u8 {
    let found = local_reattach_secret(args.job_id, args.secret_file.as_deref(), stdin);
    drive_attach_inner(
        client,
        args,
        found,
        reattach::Wait::new(),
        out,
        err,
        interrupts,
    )
    .await
}

pub async fn drive_attach<C: ExecClient + ?Sized>(
    client: &C,
    args: &AttachArgs,
    secret: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
    interrupts: &mut mpsc::Receiver<()>,
) -> u8 {
    let found = ReattachSecret {
        secret: secret.into(),
        default_file: None,
        saved_file: None,
    };
    drive_attach_inner(
        client,
        args,
        found,
        reattach::Wait::new(),
        out,
        err,
        interrupts,
    )
    .await
}

/// The lookup `ck motor attach` and `ck motor cancel` share: the file an
/// attach finds for a job (the default one named by the job ID, or the explicit
/// `--secret-file`), and the default file retained for later job inspection.
#[derive(Debug)]
pub struct ReattachSecret {
    pub secret: String,
    pub default_file: Option<PathBuf>,
    /// The file `ck motor run` saved for this job, so a cancel can delete it.
    pub saved_file: Option<SecretFile>,
}

/// Find or read the secret for `job_id`. `open_default` supplies the default
/// file (production: ck-motor's data directory); tests pass another. Without a
/// usable default file the secret is read from `stdin`.
pub fn reattach_secret(
    job_id: Uuid,
    secret_file: Option<&Path>,
    stdin: impl Read,
    open_default: impl FnOnce(Uuid) -> Option<SecretFile>,
) -> ReattachSecret {
    if let Some(path) = secret_file {
        return ReattachSecret {
            secret: fs::File::open(path).map(read_secret).unwrap_or_default(),
            default_file: None,
            saved_file: None,
        };
    }
    match open_default(job_id) {
        Some(default) => ReattachSecret {
            secret: read_secret(&default.file),
            default_file: Some(default.path.clone()),
            saved_file: Some(default),
        },
        None => ReattachSecret {
            secret: read_secret(stdin),
            default_file: None,
            saved_file: None,
        },
    }
}

/// Why no secret was found for `job_id`, or `None` when there is one.
///
/// Without a secret ck-motor answers "no such job for this caller" (a wrong
/// secret and an unknown job look the same on purpose), which sends the caller
/// looking for a missing job. The usual cause is a job started with
/// `--secret-file`: its secret is in that file, not in ck-motor's saved copies.
fn missing_secret(
    job_id: Uuid,
    secret_file: Option<&Path>,
    found: &ReattachSecret,
) -> Option<String> {
    if !found.secret.is_empty() {
        return None;
    }
    Some(match secret_file {
        Some(path) => format!("cannot read a secret from {}", path.display()),
        None => format!(
            "no saved secret for {job_id} and none on stdin; if the job was started with --secret-file, pass the same --secret-file PATH"
        ),
    })
}

/// The secret for an attach or cancel, from ck-motor's own data directory.
fn local_reattach_secret(
    job_id: Uuid,
    secret_file: Option<&Path>,
    stdin: impl Read,
) -> ReattachSecret {
    let directory = existing_default_secret_directory().ok().flatten();
    reattach_secret(job_id, secret_file, stdin, |id| {
        directory.and_then(|directory| SecretFile::open_default(&directory, id))
    })
}

async fn drive_attach_inner<C: ExecClient + ?Sized>(
    client: &C,
    args: &AttachArgs,
    found: ReattachSecret,
    mut recovery: reattach::Wait,
    out: &mut dyn Write,
    err: &mut dyn Write,
    interrupts: &mut mpsc::Receiver<()>,
) -> u8 {
    let default_secret_file = found.default_file;
    if args.status {
        let status = wait_for_motor(|| client.status_json(args.job_id, &found.secret), err);
        let Some(status) = reattach::or_interrupted(interrupts, status).await else {
            return reattach::interrupted(args, err);
        };
        return match status {
            Ok(value) => {
                let status: JobStatusReply = match serde_json::from_value(value.clone()) {
                    Ok(status) => status,
                    Err(_) => {
                        return attach_failure(
                            SubmitError::Unknown("unreadable job status".into()),
                            "attach",
                            err,
                        )
                    }
                };
                let code = status.terminal.as_ref().map_or(0, outcome_exit_code);
                let code = Command::Attach.json_status(&mut *out, &mut *err, &value, code);
                let _ = writeln!(
                    err,
                    "checkout: {}",
                    status_checkout(&value).unwrap_or("unknown")
                );
                if status.terminal.is_some() {
                    if let Some(path) = &default_secret_file {
                        let _ = retain_terminal_secret(path);
                    }
                }
                code
            }
            Err(failure) => attach_failure(failure, "attach", err),
        };
    }
    let attach = || client.attach(args.job_id, &found.secret);
    let stream = match recovery.reach(attach, err, interrupts).await {
        None => return reattach::interrupted(args, err),
        Some(Ok(stream)) => stream,
        Some(Err(failure)) => return initial_reattach_failure(failure, args, &recovery, err),
    };
    consume(
        client,
        stream,
        Session {
            records: None,
            returns: returned_files::Returns::new(
                client
                    .local_workspace()
                    .map(Path::to_path_buf)
                    .or_else(|| workspace_root(None).ok()),
                None,
                cortexkit_exec_remote_types::RETURN_CHUNKED_MAX_BYTES_CAP,
            ),
            files_copied: None,
            job_id: Some(args.job_id),
            // Reuse the same caller-provided credential, not stream metadata.
            secret: Some(found.secret),
            secret_file: found.saved_file,
            secret_for_attach: None,
            default_secret_directory: None,
            default_secret_file,
            cancel: recovery.cancel,
            initial_recovery: recovery.announced.then_some(recovery),
            attach_secret_path: args.secret_file.clone(),
        },
        out,
        err,
        interrupts,
    )
    .await
}

fn initial_reattach_failure(
    failure: SubmitError,
    args: &AttachArgs,
    recovery: &reattach::Wait,
    err: &mut dyn Write,
) -> u8 {
    let code = attach_failure(failure, "attach", err);
    if code == EXIT_UNKNOWN && Instant::now() >= recovery.deadline {
        reattach_hint(
            Some(args.job_id),
            args.secret_file.as_deref(),
            "attach",
            err,
        );
    }
    code
}

/// Report a failed reattach or cancel under `name` (`attach` or `cancel`).
fn attach_failure(failure: SubmitError, name: &str, err: &mut dyn Write) -> u8 {
    let (message, code) = match failure {
        SubmitError::NotSent(message) | SubmitError::CapabilityUnavailable(message) => {
            (message, EXIT_REFUSED)
        }
        SubmitError::Unknown(message) => (message, EXIT_UNKNOWN),
    };
    let _ = writeln!(err, "ck motor {name}: {message}");
    code
}

/// `ck motor cancel JOB_ID`: ask ck-motor to stop a direct job found through its
/// reattach secret, then report the job's state as one line on `out`. Only the
/// caller that started the job, or one holding its secret, is admitted; a wrong
/// secret is refused exactly like an unknown job ID. If the module requires a
/// checkout match, use `--force` to cancel from a different checkout.
pub async fn drive_cancel<C: ExecClient + ?Sized>(
    client: &C,
    args: &CancelArgs,
    secret: &str,
    saved_file: Option<SecretFile>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    if !args.force {
        let status = wait_for_motor(|| client.status_json(args.job_id, secret), err)
            .await
            .ok();
        let checkout = status.as_ref().and_then(status_checkout);
        // Only a successful status reply with an explicit false disables the guard.
        let requires_force = status
            .as_ref()
            .and_then(|status| status.get(crate::module::CANCEL_CHECKOUT_FORCE_FIELD))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        if requires_force
            && (checkout.is_none() || client.local_workspace() != checkout.map(Path::new))
        {
            let _ = writeln!(
                err,
                "ck motor cancel: job checkout: {}; run the cancel from that checkout or pass --force; no cancel sent",
                checkout.unwrap_or("unknown")
            );
            return EXIT_USAGE;
        }
    }
    cancel_before_eof(client, args.job_id, secret, saved_file, true, out, err).await
}

fn status_checkout(status: &serde_json::Value) -> Option<&str> {
    status
        .get("checkout")
        .and_then(serde_json::Value::as_str)
        .filter(|checkout| Path::new(checkout).is_absolute())
}

/// [`drive_cancel`], passing its one line through verbatim. `out` in the CLI is
/// line-buffered, so a reader that filters the line still sees a whole line.
async fn cancel_before_eof<C: ExecClient + ?Sized>(
    client: &C,
    job_id: Uuid,
    secret: &str,
    saved_file: Option<SecretFile>,
    flush: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let mut line = Vec::new();
    let code = cancel_line(client, job_id, secret, saved_file, &mut line, err).await;
    let _ = out.write_all(&line);
    if flush {
        let _ = out.flush();
    }
    code
}

async fn cancel_line<C: ExecClient + ?Sized>(
    client: &C,
    job_id: Uuid,
    secret: &str,
    saved_file: Option<SecretFile>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    // A cancel on a job that already ended is a no-op, but reporting its
    // outcome needs one status read. The read is best effort: a cancel asking
    // only for the job to stop must not depend on the runner answering.
    let mut ended = match wait_for_motor(|| client.status(job_id, secret), err).await {
        Ok(status) => status.terminal,
        Err(_) => None,
    };
    let already_finished = ended.is_some();
    if ended.is_none() {
        if let Err(error) = wait_for_motor(
            || async {
                client
                    .cancel(job_id, Some(secret))
                    .await
                    .map_err(SubmitError::NotSent)
            },
            err,
        )
        .await
        {
            // The cancel is idempotent, so a call that may not have been sent
            // is a refusal: connect again and run it again.
            return attach_failure(error, "cancel", err);
        }
        // The acknowledgement means the cancel is durable, not that the job
        // stopped. Read the state once to name a job that ended in the meantime.
        ended = wait_for_motor(|| client.status(job_id, secret), err)
            .await
            .ok()
            .and_then(|status| status.terminal);
    }
    let Some(terminal) = ended else {
        let _ = writeln!(out, "cancelled");
        return 0;
    };
    // File existence no longer indicates whether the job ended: completed jobs
    // retain their credential for inspection. Use the state read before cancel.
    if let Some(file) = saved_file.filter(|file| file.is_default) {
        let _ = retain_terminal_secret(&file.path);
    }
    if already_finished {
        let _ = writeln!(out, "already finished: {}", describe_outcome(&terminal));
    } else {
        let _ = writeln!(out, "cancelled");
    }
    0
}

/// A job outcome in a few words for `ck motor cancel`'s one-line report.
fn describe_outcome(terminal: &TerminalRecord) -> String {
    let id = terminal.job_id;
    if let Some(killed) = &terminal.killed {
        let reason = match killed {
            Killed::Cancel => "cancelled".to_string(),
            Killed::Deadline => "reached its timeout".to_string(),
            other => format!("{other:?}"),
        };
        return format!("{reason} (job_id={id})");
    }
    let detail = terminal
        .refusal_detail
        .as_deref()
        .map(|detail| format!(": {detail}"))
        .unwrap_or_default();
    let outcome = match &terminal.outcome {
        Outcome::Exit { code } => format!("exit {code}"),
        Outcome::WindowsExit { code } => format!("exit {code}"),
        Outcome::Signal { signal } => format!("killed by signal {signal}"),
        Outcome::Cancelled => "cancelled".into(),
        Outcome::RefusedBeforeStart { reason } => {
            format!("refused before start: {reason:?}{detail}")
        }
        Outcome::OutcomeUnknown => "outcome unknown".into(),
        other => format!("{other:?}"),
    };
    format!("{outcome} (job_id={id})")
}

async fn consume<C: ExecClient + ?Sized>(
    client: &C,
    mut stream: Box<dyn RecordStream>,
    mut session: Session,
    out: &mut dyn Write,
    err: &mut dyn Write,
    interrupts: &mut mpsc::Receiver<()>,
) -> u8 {
    let name = if session.job_id.is_some() {
        "attach"
    } else {
        "run"
    };
    let mut job_id = session.job_id;
    let mut admitted = false;
    let mut hosted_placement_pending = false;
    let mut received = false;
    let mut last_output_seq: Option<u64> = None;
    let mut recovery = session.initial_recovery.take();
    let mut cancel_wanted = session.cancel;
    let mut cancel_sent = false;
    if let Some(id) = job_id.filter(|_| cancel_wanted) {
        cancel_sent = send_cancel(client, id, session.secret.as_deref(), name, err).await;
    }
    let mut queue_display = QueueDisplay::new(name == "run" && client.offer_gate_spill());
    // Most jobs start within seconds, so status is first read after 5 s and
    // then every 2 s; a job that starts promptly costs no status reads.
    let mut status_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(5),
        Duration::from_secs(2),
    );
    status_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let next = tokio::select! {
            next = stream.next() => next,
            status = async {
                status_tick.tick().await;
                tokio::time::timeout(Duration::from_secs(2), client.status(job_id.unwrap(), session.secret.as_deref().unwrap())).await
            // Hosted placement happens before Accepted, but the initial progress
            // record already gives the CLI the job's ID and secret.
            }, if name == "run" && (admitted || hosted_placement_pending) && job_id.is_some() && session.secret.is_some() && !queue_display.started && recovery.is_none() => {
                if let Ok(Ok(status)) = status {
                    // Before Accepted, only show a wait reported by ck-motor itself.
                    if admitted || status.waiting_on.as_deref().is_some_and(|waiting| {
                        linux_lease_wait(waiting)
                            || waiting.starts_with(crate::hosted::MACOS_LEASE_WAIT_LABEL)
                            || waiting.starts_with(crate::hosted::WINDOWS_LEASE_WAIT_LABEL)
                            || waiting.starts_with(crate::hosted::outage::UNREACHABLE_LABEL)
                            || waiting.starts_with(crate::hosted::outage::SERVER_UNREACHABLE_LABEL)
                            || waiting.starts_with(crate::hosted::outage::VAULT_LOCKED_LABEL)
                    }) {
                        queue_display.observe(&status, err);
                    }
                }
                continue;
            }
            Some(()) = interrupts.recv() => {
                if cancel_wanted {
                    let _ = writeln!(err, "ck motor {name}: stopped waiting; a cancel was requested. {}", job_hint(job_id));
                    return EXIT_UNKNOWN;
                }
                cancel_wanted = true;
                let _ = writeln!(err, "ck motor {name}: cancelling; waiting for the job to stop (interrupt again to stop waiting)");
                if let Some(id) = job_id {
                    cancel_sent = send_cancel(client, id, session.secret.as_deref(), name, err).await;
                }
                continue;
            }
        };
        let route_lost = match &next {
            Ok(None) => true,
            Err(failure) => failure.code.as_deref().is_some_and(|code| {
                matches!(code, "outcome_unknown" | "route_closed")
                    || reattach::unavailable_code(code)
            }),
            Ok(Some(_)) => false,
        };
        if route_lost {
            if let (Some(id), Some(secret)) = (job_id, session.secret.as_deref()) {
                let retry_at = Instant::now()
                    + if recovery.is_some() {
                        Duration::from_secs(1)
                    } else {
                        Duration::ZERO
                    };
                let wait = recovery.get_or_insert_with(reattach::Wait::new);
                // Returned files and the terminal come after all output, so they
                // arrive again in full.
                let from_seq = last_output_seq.map_or(0, |seq| seq.saturating_add(1));
                loop {
                    let result = tokio::select! {
                        biased;
                        Some(()) = interrupts.recv() => None,
                        result = async {
                            tokio::time::sleep_until(retry_at.min(wait.deadline)).await;
                            wait.retry(|| client.attach_from(id, secret, from_seq), name, err).await
                        } => Some(result),
                    };
                    match result {
                        Some(Ok(replacement)) => {
                            stream = replacement;
                            session.returns.restart();
                            received = false;
                            if cancel_wanted && !cancel_sent {
                                cancel_sent =
                                    send_cancel(client, id, Some(secret), name, err).await;
                            }
                            break;
                        }
                        Some(Err(failure)) => {
                            attach_failure(failure, "attach", err);
                            session.reattach_hint(job_id, name, err);
                            return EXIT_UNKNOWN;
                        }
                        None if cancel_wanted => {
                            let _ = writeln!(
                                err,
                                "ck motor {name}: stopped waiting; a cancel was requested. {}",
                                job_hint(job_id)
                            );
                            session.reattach_hint(job_id, name, err);
                            return EXIT_UNKNOWN;
                        }
                        None => {
                            // Deliver the cancel once we have a live route and the
                            // same job's secret. Do not send it to the stale route.
                            cancel_wanted = true;
                            let _ = writeln!(err, "ck motor {name}: cancelling; waiting for the job to stop (interrupt again to stop waiting)");
                        }
                    }
                }
                continue;
            }
        }
        let bytes = match next {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                let _ = writeln!(
                    err,
                    "ck motor {name}: outcome unknown: the stream ended without an outcome. {}",
                    job_hint(job_id)
                );
                if name == "run" {
                    session.reattach_hint(job_id, name, err);
                }
                return EXIT_UNKNOWN;
            }
            Err(failure) => {
                if failure.code.as_deref() == Some(crate::module::OUTPUT_UNAVAILABLE) {
                    // The job's end is known, so nothing here is uncertain but the output.
                    let _ = writeln!(err, "ck motor {name}: {}", failure.message);
                    return EXIT_UNKNOWN;
                }
                if name == "run"
                    && recovery.is_some()
                    && !matches!(
                        failure.code.as_deref(),
                        Some("outcome_unknown" | "route_closed")
                    )
                {
                    attach_failure(SubmitError::NotSent(failure.message), "attach", err);
                    session.reattach_hint(job_id, name, err);
                    return EXIT_UNKNOWN;
                }
                if !received && failure.code.as_deref() == Some("motor_job_not_found") {
                    return attach_failure(SubmitError::NotSent(failure.message), "attach", err);
                }
                if !received
                    && failure
                        .code
                        .as_deref()
                        .is_some_and(|code| REFUSED_BEFORE_JOB.contains(&code))
                {
                    let _ = writeln!(
                        err,
                        "ck motor {name}: refused before start: {}",
                        failure.message
                    );
                    return EXIT_REFUSED;
                }
                if !received
                    && failure.code.as_deref() == Some(crate::module::HOSTED_TEST_UNAVAILABLE)
                {
                    let _ = writeln!(
                        err,
                        "ck motor {name}: --hosted unavailable: {}",
                        failure.message
                    );
                    return EXIT_USAGE;
                }
                let _ = writeln!(
                    err,
                    "ck motor {name}: outcome unknown: {}. {}",
                    failure.message,
                    job_hint(job_id)
                );
                if name == "run" {
                    session.reattach_hint(job_id, name, err);
                }
                return EXIT_UNKNOWN;
            }
        };
        received = true;
        let mut value: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => {
                let _ = writeln!(err, "ck motor: skipped an unreadable record");
                continue;
            }
        };
        // Echoed on the attach stream: the other record that carries it is
        // the run stream's first, which probe_direct_job already copied.
        if let Some(secret) = value.get("direct_job_secret").and_then(|s| s.as_str()) {
            session.secret_for_attach = Some(secret.into());
        }
        if let Some(direct_job) = value
            .as_object_mut()
            .and_then(|record| record.remove("direct_job"))
        {
            if name == "attach" || session.secret_for_attach.is_some() {
                let _ = writeln!(
                    err,
                    "ck motor {name}: ignored a direct_job record on an attach stream"
                );
            } else if session.secret.is_none() {
                if let (Some(id), Some(secret)) = (
                    direct_job["job_id"].as_str().and_then(|id| id.parse().ok()),
                    direct_job["secret"].as_str(),
                ) {
                    job_id = Some(id);
                    session.secret = Some(secret.into());
                    if session.secret_file.is_none() {
                        session.secret_file = session
                            .default_secret_directory
                            .as_deref()
                            .and_then(|directory| SecretFile::create_default(directory, id).ok());
                    }
                    if let Some(file) = session.secret_file.as_mut() {
                        if file.save(secret).is_err() {
                            let _ = writeln!(
                                err,
                                "ck motor run: could not save the reattach secret for job_id={id}"
                            );
                            return EXIT_UNKNOWN;
                        }
                        let _ = writeln!(
                            err,
                            "ck motor run: job_id={id} secret-file={}",
                            file.path.display()
                        );
                    } else {
                        let _ = writeln!(
                            err,
                            "ck motor run: could not save the reattach secret for job_id={id}"
                        );
                        return EXIT_UNKNOWN;
                    }
                    // Ctrl-C came before the job's ID. A job that waits for a server
                    // isn't accepted for hours, so the cancel can't wait for that.
                    if cancel_wanted && !cancel_sent {
                        cancel_sent = send_cancel(client, id, Some(secret), name, err).await;
                    }
                }
            }
        }
        // The direct route adds its own `hosted` display data beside the
        // record's fields. Take it out before decoding:
        // the shared terminal record has a `hosted` field of a different
        // shape, and the record would otherwise fail to decode.
        let hosted = value
            .as_object_mut()
            .and_then(|record| record.remove("hosted"))
            .and_then(|v| {
                serde_json::from_value::<crate::hosted::placement::DirectHostedDisplay>(v).ok()
            });
        hosted_placement_pending = hosted
            .as_ref()
            .is_some_and(|state| !state.run_sent && state.placement.is_none());
        if let Some(cap) = value
            .as_object_mut()
            .and_then(|record| record.remove("return_cap_bytes"))
            .and_then(|v| v.as_u64())
        {
            session.returns.job_cap(cap);
        }
        if let Some(paths) = value
            .as_object_mut()
            .and_then(|record| record.remove("return_paths"))
        {
            if let Ok(paths) = serde_json::from_value::<Vec<String>>(paths) {
                session.returns.requested(paths);
            }
        }
        if let Some(workspace) = value
            .as_object_mut()
            .and_then(|record| record.remove("return_workspace"))
        {
            if let Some(workspace) = workspace.as_str() {
                session.returns.job_workspace(workspace);
            }
        }
        // The direct v1 interface attaches the runner's stored result as
        // metadata. Newer streams also support standalone shared records.
        if let Some(result) = value
            .as_object_mut()
            .and_then(|record| record.remove("return_result"))
        {
            if let Ok(result) = serde_json::from_value::<motor_protocol::ReturnResult>(result) {
                if let Some(result) = crate::agent_route::return_record(result, "") {
                    session.returns.legacy(&result);
                }
            }
        }
        let record: StreamRecord = match serde_json::from_value(value) {
            Ok(record) => record,
            Err(error) => {
                let _ = writeln!(
                    err,
                    "ck motor {name}: skipped an unreadable record: {error}"
                );
                continue;
            }
        };
        if let Some(capture) = &mut session.records {
            if let Err(error) = capture.record(&record) {
                let _ = writeln!(err, "ck motor {name}: record capture failed: {error}");
                return EXIT_UNKNOWN;
            }
        }
        match record {
            StreamRecord::Accepted(accepted) => {
                admitted = true;
                if let Some(state) = &hosted {
                    use crate::hosted::placement::{terminal_placement, FIRST_PARTY};
                    let placement = state
                        .placement
                        .as_ref()
                        .map(terminal_placement)
                        .unwrap_or_else(|| {
                            if accepted.placement()
                                == Some(&cortexkit_exec_remote_types::Placement::new(FIRST_PARTY))
                            {
                                FIRST_PARTY.into()
                            } else {
                                "first_party/unknown".into()
                            }
                        });
                    let copy = state
                        .workspace_slot
                        .map_or_else(String::new, |n| format!(", checkout copy {n}"));
                    let _ = writeln!(
                        err,
                        "ck motor {name}: placement: {placement}{copy}, max runtime: {} s",
                        state.max_runtime_s.unwrap_or_default()
                    );
                }
                job_id = Some(accepted.job_id);
                if let Some(names) = accepted.env_not_forwarded.filter(|n| !n.is_empty()) {
                    let _ = writeln!(
                        err,
                        "ck motor {name}: not forwarded to the job: {}",
                        names.join(", ")
                    );
                }
                if cancel_wanted && !cancel_sent {
                    cancel_sent = send_cancel(
                        client,
                        accepted.job_id,
                        session.secret.as_deref(),
                        name,
                        err,
                    )
                    .await;
                }
            }
            StreamRecord::Output(output) => {
                if name == "run" {
                    queue_display.started(err);
                }
                // Older records can come again; a sequence is shared by
                // stdout and stderr, so one high-water mark covers both.
                if last_output_seq.is_some_and(|seq| output.seq <= seq) {
                    continue;
                }
                // Output numbers start at 1. Older output is dropped once a job has
                // written too much, which matters only if it wasn't shown yet.
                let next = last_output_seq.map_or(1, |seq| seq + 1);
                if let Some(kept) = output.truncated_before_seq.filter(|seq| *seq > next) {
                    let _ = writeln!(
                        err,
                        "ck motor {name}: output is missing here: the job wrote more than is kept (parts {next} to {} are gone)",
                        kept - 1
                    );
                }
                last_output_seq = Some(output.seq);
                // Only new output ends a recovery window: replayed acceptance
                // alone must not let a repeatedly closing route wait forever.
                recovery = None;
                let bytes = &output.bytes.0;
                let _ = match output.stream {
                    OutputStream::Stderr => err.write_all(bytes).and_then(|()| err.flush()),
                    _ => out.write_all(bytes).and_then(|()| out.flush()),
                };
            }
            StreamRecord::Terminal(terminal) => {
                let files_incomplete = session.returns.finish(&terminal, name, err).await;
                if let Some(state) = &hosted {
                    let _ = writeln!(
                        err,
                        "ck motor {name}: job_id={} {}{}",
                        terminal.job_id,
                        state.billed_line(),
                        memory_use(&terminal)
                    );
                }
                if let Some(file) = session.secret_file.as_ref().filter(|file| file.is_default) {
                    let _ = retain_terminal_secret(&file.path);
                }
                if let Some(path) = &session.default_secret_file {
                    let _ = retain_terminal_secret(path);
                }
                return settle_named(&terminal, name, files_incomplete, err);
            }
            StreamRecord::Started(_) => {
                if name == "run" {
                    queue_display.started(err);
                }
            }
            StreamRecord::Progress(progress)
                if progress.detail().is_some_and(|detail| {
                    crate::motor::is_result_notice(detail)
                        || detail.starts_with(crate::snapshot::letter_case::SHARED_FILES_LABEL)
                }) =>
            {
                let notice = progress.detail().unwrap_or_default();
                let _ = writeln!(err, "ck motor {name}: {notice}");
            }
            StreamRecord::Progress(progress) if name == "run" => {
                if progress.inputs_captured_at_ms().is_some() {
                    if let Some(notice) = session.files_copied.take() {
                        let _ = writeln!(err, "ck motor run: {notice}");
                    }
                }
                queue_display.progress(&progress, err);
            }
            StreamRecord::ReturnResult(result) => session.returns.legacy(&result),
            StreamRecord::ReturnChunk(chunk) => session.returns.chunk(&chunk),
            StreamRecord::ReturnManifest(manifest) => {
                // Started occupies sequence zero even when the job emits no output.
                session
                    .returns
                    .manifest(&manifest, last_output_seq.unwrap_or(0))
            }
            _ => {}
        }
    }
}

fn retain_terminal_secret(path: &Path) -> std::io::Result<()> {
    // Completed jobs remain inspectable with the same credential. Start the
    // secret-file cleanup window at completion, not submission.
    crate::local_files::set_modified(path, SystemTime::now())
}

fn reattach_hint(
    job_id: Option<Uuid>,
    secret_file: Option<&Path>,
    name: &str,
    err: &mut dyn Write,
) {
    if let Some(id) = job_id {
        let file = secret_file
            .map(|path| {
                format!(
                    " {}",
                    command_line(&["--secret-file".into(), path.display().to_string()])
                )
            })
            .unwrap_or_default();
        let _ = writeln!(err, "ck motor {name}: outcome unknown; reattach with `ck motor attach {id}{file}` (otherwise read the saved secret from stdin)");
    }
}

async fn send_cancel<C: ExecClient + ?Sized>(
    client: &C,
    id: Uuid,
    secret: Option<&str>,
    name: &str,
    err: &mut dyn Write,
) -> bool {
    if let Err(error) = client.cancel(id, secret).await {
        let _ = writeln!(
            err,
            "ck motor {name}: cancel request for job_id={id} failed: {error}"
        );
        return false;
    }
    true
}

fn job_hint(job_id: Option<Uuid>) -> String {
    match job_id {
        Some(id) => format!(
            "job_id={id}; the job may still be running until it ends or reaches its timeout"
        ),
        None => "the job ID was never received".into(),
    }
}

/// The exit status for a terminal record, after reporting job problems to `err`.
pub fn settle(terminal: &TerminalRecord, err: &mut dyn Write) -> u8 {
    settle_named(terminal, "run", false, err)
}

fn settle_named(
    terminal: &TerminalRecord,
    name: &str,
    files_incomplete: bool,
    err: &mut dyn Write,
) -> u8 {
    let id = terminal.job_id;
    let output_notice = output_incomplete::Notice::from_terminal(terminal);
    // Output evidence gets a fixed warning, not the general detail display.
    let detail = terminal
        .refusal_detail
        .as_deref()
        .filter(|_| output_notice.is_none());
    let message = match (&terminal.killed, &terminal.outcome) {
        // The first thing a new user meets: what to do comes before the codes.
        (_, Outcome::RefusedBeforeStart { .. })
            if detail.and_then(|s| s.split(':').next()) == Some("hosted_account_not_found") =>
        {
            Some(format!(
                "refused before start: {} (hosted_account_not_found, job_id={id})",
                crate::causes::ACCOUNT_PERMISSION_MESSAGE
            ))
        }
        (_, Outcome::RefusedBeforeStart { .. })
            if detail.is_some_and(|detail| detail.starts_with("hosted_account_auth_required")) =>
        {
            Some(format!(
                "refused before start: builds need a CortexKit account. Sign in with `ck account \
                 login`, then start the job again (hosted_account_auth_required, job_id={id})"
            ))
        }
        (_, Outcome::RefusedBeforeStart { reason }) => {
            let reason: String = reason.clone().into();
            let detail = detail.map(|detail| format!(": {detail}")).unwrap_or_default();
            let retry = terminal
                .retry_after_ms
                .map(|ms| format!(" (retry after {ms} ms)"))
                .unwrap_or_default();
            // Submitting again puts the job at the end of the line.
            let longer = if name == "run" && reason == "queue_wait_exceeded" {
                "; a longer --queue-wait keeps its place in the line"
            } else {
                ""
            };
            Some(format!(
                "refused before start: {reason}{detail}{retry}{longer} (job_id={id})"
            ))
        }
        (Some(Killed::Deadline), _) => {
            Some(format!("job_id={id} reached its timeout and was stopped"))
        }
        (Some(Killed::Cancel), _) | (_, Outcome::Cancelled) => Some(format!(
            "job_id={id} was cancelled{}",
            cancel_any::who_cancelled(terminal)
        )),
        (_, Outcome::WindowsExit { code }) if u8::try_from(*code).is_err() => Some(format!(
            "job_id={id} ended with the Windows exit code 0x{code:08X}, which this command can only show as exit status {}",
            exit_code(terminal)
        )),
        (_, Outcome::Exit { .. } | Outcome::WindowsExit { .. } | Outcome::Signal { .. }) => None,
        (_, Outcome::OutcomeUnknown) if terminal.execution_ended() => Some(format!(
            "outcome unknown for job_id={id}: the server lost its result. Nothing of the job \
             is still running, but its command may have run in part or to the end; start it \
             again if repeating it does no harm"
        )),
        (_, Outcome::HistoryExpired) if detail.is_some() => {
            Some(format!("{} (job_id={id})", detail.unwrap_or_default()))
        }
        (_, outcome) => Some(format!(
            "outcome unknown ({outcome:?}) for job_id={id}{}",
            cancel_any::who_cancelled(terminal)
        )),
    };
    if let Some(message) = message {
        let _ = writeln!(err, "ck motor {name}: {message}");
    }
    if let Some(message) = memory_kill_message(terminal) {
        let _ = writeln!(err, "ck motor {name}: {message}");
    }
    if let Some(message) = last_pipe::failed_part(terminal) {
        let _ = writeln!(err, "ck motor {name}: {message}");
    }
    if let Some(notice) = output_notice {
        notice.report(terminal, name, err);
    }
    if files_incomplete && returned_files::report_incomplete_after_success(terminal, name, err) {
        return EXIT_OUTPUT_INCOMPLETE;
    }
    exit_code(terminal)
}

/// A sampled peak can exceed the reservation when the server allows a burst.
fn memory_use(terminal: &TerminalRecord) -> String {
    let Some(peak) = terminal.memory_peak_working_mib() else {
        return String::new();
    };
    let mut line = format!(", peak memory observed: {:.1} GiB", peak as f64 / 1024.0);
    if let Some(reserved) = terminal.memory_stated_mib() {
        line.push_str(&format!("; reserved: {} GiB", reserved as f64 / 1024.0));
    }
    line
}

/// Why the server stopped a job for memory when the job itself could not say:
/// a job that reaches its own limit already prints the runner's advice in its
/// output, but a server stopping the whole job VM leaves only the terminal's
/// memory-kill cause.
fn memory_kill_message(terminal: &TerminalRecord) -> Option<String> {
    let cause = terminal.oom_kill()?.cause();
    if cause == cortexkit_exec_remote_types::OOM_KILL_CAUSE_JOB_LIMIT {
        return None;
    }
    let id = terminal.job_id;
    let figures = match (
        terminal.memory_peak_working_mib(),
        terminal.memory_stated_mib(),
    ) {
        (Some(peak), Some(reserved)) => {
            format!(" (peak memory observed: {peak} MiB; reserved: {reserved} MiB)")
        }
        (Some(peak), None) => format!(" (peak memory observed: {peak} MiB)"),
        (None, Some(reserved)) => format!(" (reserved: {reserved} MiB)"),
        (None, None) => String::new(),
    };
    Some(match cause {
        cortexkit_exec_remote_types::OOM_KILL_CAUSE_HOST_PRESSURE => format!(
            "job_id={id} was stopped because the server ran short of memory, not by its own limit{figures}; rerun it as is"
        ),
        cortexkit_exec_remote_types::OOM_KILL_CAUSE_HOST_OOM => format!(
            "job_id={id} was killed by the server's out-of-memory killer, not by its own limit{figures}; rerun it as is"
        ),
        other => format!("job_id={id} was stopped for memory ({other}){figures}"),
    })
}

/// The documented exit status for a streamed terminal record.
pub fn exit_code(terminal: &TerminalRecord) -> u8 {
    if matches!(
        (&terminal.killed, &terminal.outcome),
        (None, Outcome::Exit { code: 0 })
    ) && output_incomplete::Notice::from_terminal(terminal)
        .is_some_and(output_incomplete::Notice::confirmed)
    {
        return EXIT_OUTPUT_INCOMPLETE;
    }
    outcome_exit_code(terminal)
}

/// The status of the remote outcome alone, without any CLI output warning.
fn outcome_exit_code(terminal: &TerminalRecord) -> u8 {
    // A runner kill is reported with whatever status the killed process left,
    // so the kill reason decides before the outcome does.
    match terminal.killed {
        Some(Killed::Deadline) => return EXIT_TIMEOUT,
        Some(Killed::Cancel) => return EXIT_CANCELLED,
        _ => {}
    }
    match &terminal.outcome {
        Outcome::Exit { code } => u8::try_from(*code).unwrap_or(1),
        Outcome::WindowsExit { code } => u8::try_from(*code).unwrap_or(1),
        Outcome::Signal { signal } => u8::try_from(128 + i64::from(*signal)).unwrap_or(255),
        Outcome::Cancelled => EXIT_CANCELLED,
        Outcome::RefusedBeforeStart { .. } => EXIT_REFUSED,
        _ => EXIT_UNKNOWN,
    }
}

/// The ck-motor route over the subc daemon, opened the same way AFT (the agent
/// tool that runs `runon` commands) opens its own: ask the daemon which module
/// provides the `exec-remote/v1` capability, which is ck-motor, and open a
/// route to it. This process presents no module identity, so the daemon
/// attests it as `Principal::Direct`.
pub struct SubcClient {
    consumer: SubcConsumer,
    route: Mutex<Option<ClientRoute>>,
    return_workspace: Option<PathBuf>,
    allow_spill: bool,
    hosted: bool,
    boat_only: bool,
    placement: Option<motor_lease::Placement>,
    offer_gate_spill: bool,
    /// The name its routes are opened under.
    harness: &'static str,
}

struct ClientRoute {
    handle: RouteHandle,
    module_id: String,
}

impl SubcClient {
    pub async fn connect(workspace: &Path) -> Result<Self, String> {
        Self::connect_classified(workspace)
            .await
            .map_err(|failure| match failure {
                SubmitError::NotSent(message)
                | SubmitError::CapabilityUnavailable(message)
                | SubmitError::Unknown(message) => message,
            })
    }

    async fn connect_classified(workspace: &Path) -> Result<Self, SubmitError> {
        let client = Self::connect_for_attach(workspace).await?;
        client.refresh_route().await?;
        Ok(client)
    }

    async fn connect_for_attach(workspace: &Path) -> Result<Self, SubmitError> {
        let consumer = SubcConsumer::connect_default(ConsumerOptions::default())
            .await
            .map_err(|e| SubmitError::Unknown(format!("connect to the CortexKit service: {e}")))?;
        Ok(Self::with_consumer(workspace, consumer))
    }

    fn with_consumer(workspace: &Path, consumer: SubcConsumer) -> Self {
        Self {
            consumer,
            route: Mutex::new(None),
            return_workspace: workspace_root(Some(workspace)).ok(),
            allow_spill: false,
            hosted: false,
            boat_only: false,
            placement: None,
            offer_gate_spill: false,
            harness: "ck-motor-run",
        }
    }

    async fn refresh_route(&self) -> Result<(), SubmitError> {
        self.open_route(connection_error).await
    }

    async fn open_route(&self, classify: fn(CallError) -> SubmitError) -> Result<(), SubmitError> {
        let module_id = self
            .consumer
            .resolve_provider(crate::module::CAPABILITY)
            .await
            .map_err(classify)?;
        let identity =
            BindIdentity::new(self.harness, format!("{}-{}", self.harness, Uuid::now_v7()));
        let handle = self
            .consumer
            .open_route(
                RouteTarget::ManagementSurface {
                    module_id: module_id.clone(),
                },
                identity,
                CallOptions::default(),
            )
            .await
            .map_err(classify)?;
        // A route belongs to one module placement; never reuse it for reattach.
        *self.route.lock().await = Some(ClientRoute { handle, module_id });
        Ok(())
    }

    async fn subscribe(
        &self,
        op: &str,
        params: impl serde::Serialize,
        secret: Option<&str>,
    ) -> Result<Box<dyn RecordStream>, SubmitError> {
        let route = self.route.lock().await;
        let route = route.as_ref().expect("route opened before subscribing");
        let mut subscription = self
            .consumer
            .subscribe_route(
                &route.handle,
                direct_envelope(op, params, secret),
                SubscribeOptions::default(),
            )
            .await
            .map_err(|error| {
                if op == "exec.attach" && reattach::transient_call_error(&error) {
                    SubmitError::CapabilityUnavailable(error.to_string())
                } else {
                    submit_error(error, &route.module_id)
                }
            })?;
        // Drain the SDK's bounded channel even when the terminal's stdout is slow.
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(bytes) = subscription.events().recv().await {
                if tx.send(Ok(bytes)).is_err() {
                    return;
                }
            }
            if let Err(error) = subscription.closed().await {
                let _ = tx.send(Err(stream_failure(error)));
            }
        });
        Ok(Box::new(QueuedStream(rx)))
    }
}

fn stream_failure(error: CallError) -> StreamFailure {
    let code = if matches!(error, CallError::OutcomeUnknown(_)) {
        Some("outcome_unknown")
    } else if error.close_reason().is_some() || error.is_route_dead() {
        Some("route_closed")
    } else {
        error.code()
    };
    StreamFailure {
        code: code.map(str::to_owned),
        message: error.to_string(),
    }
}

fn direct_envelope(op: &str, params: impl serde::Serialize, secret: Option<&str>) -> Vec<u8> {
    let mut value = json!({"op":op,"params":params});
    if let Some(secret) = secret {
        value["direct_secret"] = json!(secret);
    }
    serde_json::to_vec(&value).expect("serializable request")
}

fn submit_error(error: CallError, module_id: &str) -> SubmitError {
    match error {
        CallError::NotSent(_) | CallError::StaleRouteHandle(_) => {
            SubmitError::NotSent(error.to_string())
        }
        _ if error
            .code()
            .is_some_and(|code| REFUSED_BEFORE_JOB.contains(&code)) =>
        {
            SubmitError::NotSent(error.to_string())
        }
        _ if error.code() == Some("motor_job_not_found") => {
            SubmitError::NotSent(format!("{module_id} has no such job for this caller"))
        }
        _ => SubmitError::Unknown(error.to_string()),
    }
}

fn connection_error(error: CallError) -> SubmitError {
    if error.code() == Some("capability_unprovided")
        || route_open_refusal_is_transient(error.not_sent_cause())
    {
        SubmitError::CapabilityUnavailable(error.to_string())
    } else if error.code().is_some() {
        SubmitError::NotSent(error.to_string())
    } else {
        SubmitError::Unknown(error.to_string())
    }
}

/// A route.open the daemon refused because the module was changing state, for
/// example `target_unavailable` while a new ck-motor build is placed. The SDK
/// retries these only within its own route deadline, which can end before the
/// new placement is up, so the caller keeps waiting within its own limit.
fn route_open_refusal_is_transient(cause: Option<subc_client_rs::NotSentCause>) -> bool {
    matches!(
        cause,
        Some(subc_client_rs::NotSentCause::RouteOpenRefused { code })
            if subc_client_rs::is_retryable_route_open_code(&code)
    )
}

#[async_trait]
impl ExecClient for SubcClient {
    fn local_workspace(&self) -> Option<&Path> {
        self.return_workspace.as_deref()
    }
    fn offer_gate_spill(&self) -> bool {
        self.offer_gate_spill
    }
    async fn run(&self, request: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
        let params = run_params(
            request,
            self.allow_spill,
            self.hosted,
            self.boat_only,
            self.placement.as_ref(),
        );
        self.subscribe("exec.run", params, None).await
    }

    async fn attach(
        &self,
        job_id: Uuid,
        secret: &str,
    ) -> Result<Box<dyn RecordStream>, SubmitError> {
        self.attach_from(job_id, secret, 0).await
    }

    async fn attach_from(
        &self,
        job_id: Uuid,
        secret: &str,
        from_seq: u64,
    ) -> Result<Box<dyn RecordStream>, SubmitError> {
        self.open_route(|error| {
            if reattach::transient_call_error(&error) {
                SubmitError::CapabilityUnavailable(error.to_string())
            } else {
                connection_error(error)
            }
        })
        .await?;
        let request = AttachRequest::new(job_id, from_seq);
        self.subscribe("exec.attach", request, Some(secret)).await
    }

    async fn status(&self, job_id: Uuid, secret: &str) -> Result<JobStatusReply, SubmitError> {
        serde_json::from_value(self.status_json(job_id, secret).await?)
            .map_err(|_| SubmitError::Unknown("unreadable job status".into()))
    }

    async fn status_json(
        &self,
        job_id: Uuid,
        secret: &str,
    ) -> Result<serde_json::Value, SubmitError> {
        self.refresh_route().await?;
        let route = self.route.lock().await;
        let route = route.as_ref().expect("route opened before status");
        let bytes = self
            .consumer
            .request(
                &route.handle,
                direct_envelope("exec.status", json!({"job_id":job_id}), Some(secret)),
                CallOptions::default(),
            )
            .await
            .map_err(|error| submit_error(error, &route.module_id))?;
        serde_json::from_slice(&bytes)
            .map_err(|_| SubmitError::Unknown("unreadable job status".into()))
    }

    async fn cancel(&self, job_id: Uuid, secret: Option<&str>) -> Result<(), String> {
        let route = self.route.lock().await;
        let route = route.as_ref().ok_or("no route for cancellation")?;
        self.consumer
            .request(
                &route.handle,
                direct_envelope("exec.cancel", CancelRequest::new(job_id), secret),
                CallOptions::default(),
            )
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

pub(crate) fn run_params(
    request: &RunRequest,
    allow_spill: bool,
    hosted: bool,
    boat_only: bool,
    placement: Option<&motor_lease::Placement>,
) -> serde_json::Value {
    let mut params =
        serde_json::to_value(request.clone().with_progress(true)).expect("serializable request");
    for (flag, enabled) in [
        ("allow_spill", allow_spill),
        ("hosted", hosted),
        ("boat_only", boat_only),
    ] {
        if enabled {
            params[flag] = json!(true);
        }
    }
    if let Some(placement) = placement {
        params["placement"] = json!(placement);
    }
    params
}

pub(crate) struct QueuedStream(pub(crate) mpsc::UnboundedReceiver<Result<Vec<u8>, StreamFailure>>);

#[async_trait]
impl RecordStream for QueuedStream {
    async fn next(&mut self) -> Result<Option<Vec<u8>>, StreamFailure> {
        self.0.recv().await.transpose()
    }
}

/// `ck-motor run ...`: parse, connect, run, and return the exit status.
pub async fn main(args: &[String]) -> u8 {
    main_checked(args, &crate::wsl::Checks::default()).await
}

async fn main_checked(args: &[String], wsl: &crate::wsl::Checks) -> u8 {
    let args = match parse_args_checked(args, wsl) {
        Ok(Invocation::Help) => {
            return Command::Run.report(&Command::Run.help());
        }
        Ok(Invocation::Run(args)) => args,
        Err(message) => return Command::Run.usage_error(message),
    };
    // ck-motor enforces its configured cap; this local check uses the default
    // cap so an over-long timeout fails before anything is snapshotted.
    if let Some(message) =
        direct_timeout_refusal(Some(args.timeout), DEFAULT_DIRECT_EXEC_MAX_TIMEOUT_SECS)
    {
        return Command::Run.usage_error(format_args!("--timeout: {message}"));
    }
    let request = match build_request_checked(&args, wsl) {
        Ok(request) => request,
        Err(message) => {
            eprintln!("ck motor run: {message}");
            return EXIT_USAGE;
        }
    };
    let secret_file = match args
        .secret_file
        .as_deref()
        .map(SecretFile::create)
        .transpose()
    {
        Ok(file) => file,
        Err(error) => {
            eprintln!("ck motor run: cannot create secret file: {error}");
            return EXIT_USAGE;
        }
    };
    let records = match args
        .record_file
        .as_deref()
        .map(records::Capture::create)
        .transpose()
    {
        Ok(records) => records,
        Err(error) => {
            eprintln!("ck motor run: cannot create record file: {error}");
            return EXIT_USAGE;
        }
    };
    let mut interrupts = match interrupts() {
        Ok(interrupts) => interrupts,
        Err(error) => {
            eprintln!("ck motor run: refused before start: signal handlers: {error}");
            return EXIT_REFUSED;
        }
    };
    let client = tokio::select! {
        client = SubcClient::connect(Path::new(&request.workspace_key)) => client,
        _ = interrupts.recv() => {
            eprintln!("ck motor run: interrupted before submission; nothing ran");
            return EXIT_CANCELLED;
        }
    };
    let mut client = match client {
        Ok(client) => client,
        Err(message) => {
            eprintln!("ck motor run: refused before start: {message}");
            return EXIT_REFUSED;
        }
    };
    client.allow_spill = args.allow_spill;
    client.hosted = args.hosted;
    client.boat_only = args.boat_only;
    client.placement = args.placement;
    client.offer_gate_spill = matches!(
        request.platform,
        None | Some(motor_protocol::Platform::Linux)
    ) && !client.allow_spill
        && !client.hosted
        && !client.boat_only
        && client.placement.is_none();
    let mut out = console::Console::new(std::io::stdout());
    let mut err = console::Console::new(std::io::stderr());
    drive_run_recorded(
        &client,
        &request,
        secret_file,
        records,
        &mut out,
        &mut err,
        &mut interrupts,
    )
    .await
}

/// Ask the running module to mint a vault token, without enabling hosted jobs.
pub async fn hosted_check_main(args: &[String]) -> u8 {
    let command = Command::HostedCheck;
    if has_help(args, command) {
        return command.report(&command.help());
    }
    if !args.is_empty() {
        return command.usage_error(unexpected_args(args, "unexpected argument"));
    }
    let workspace = match std::env::current_dir() {
        Ok(path) => path,
        Err(_) => return EXIT_REFUSED,
    };
    let client = match SubcClient::connect(&workspace).await {
        Ok(client) => client,
        Err(_) => {
            eprintln!("hosted-check: module unavailable");
            return EXIT_REFUSED;
        }
    };
    let result = client
        .consumer
        .request(
            &client
                .route
                .lock()
                .await
                .as_ref()
                .expect("connected route")
                .handle,
            direct_envelope("hosted.check", json!({}), None),
            CallOptions::default(),
        )
        .await;
    match result
        .ok()
        .and_then(|bytes| serde_json::from_slice::<crate::hosted::check::Check>(&bytes).ok())
    {
        Some(check) => command.json_status(
            std::io::stdout().lock(),
            std::io::stderr(),
            &check,
            if check.status == "ok" {
                0
            } else {
                EXIT_REFUSED
            },
        ),
        None => {
            eprintln!("hosted-check: module refused or unavailable");
            EXIT_REFUSED
        }
    }
}
/// Exercise releasing or replacing an unconnected hosted booking through the local module.
pub async fn hosted_fence_probe_main(args: &[String]) -> u8 {
    use crate::hosted::fence_probe::{Mode, Report, Request, CALL_TIMEOUT};
    let command = Command::HostedFenceProbe;
    if has_help(args, command) {
        return command.report(&command.help());
    }
    let request = match args {
        [mode, placement] if matches!(mode.as_str(), "release" | "replace") => {
            let placement = match crate::hosted::parse_placement(placement) {
                Ok(placement) if motor_lease::valid_name(&placement.host) => placement,
                _ => {
                    return command
                        .usage_error(unexpected_args(args, "expected a tenant placement HOST/VM"))
                }
            };
            Request {
                mode: if mode == "release" {
                    Mode::Release
                } else {
                    Mode::Replace
                },
                placement,
            }
        }
        _ => {
            return command.usage_error(unexpected_args(
                args,
                "expected release or replace followed by HOST/VM",
            ))
        }
    };
    let workspace = match std::env::current_dir() {
        Ok(path) => path,
        Err(_) => return EXIT_REFUSED,
    };
    let client = match SubcClient::connect(&workspace).await {
        Ok(client) => client,
        Err(_) => {
            eprintln!("hosted-fence-probe: module unavailable");
            return EXIT_REFUSED;
        }
    };
    let result = client
        .consumer
        .request(
            &client
                .route
                .lock()
                .await
                .as_ref()
                .expect("connected route")
                .handle,
            direct_envelope(
                "hosted.fence_probe",
                serde_json::to_value(request).expect("serializable fence probe request"),
                None,
            ),
            CallOptions {
                timeout: CALL_TIMEOUT,
                ..CallOptions::default()
            },
        )
        .await;
    match result
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Report>(&bytes).ok())
    {
        Some(report) => command.json_status(
            std::io::stdout().lock(),
            std::io::stderr(),
            &report,
            if report.status == "ok" {
                0
            } else {
                EXIT_REFUSED
            },
        ),
        None => {
            eprintln!("hosted-fence-probe: module refused or unavailable");
            EXIT_REFUSED
        }
    }
}

#[cfg(test)]
mod fence_probe_tests {
    #[tokio::test]
    async fn malformed_arguments_are_refused_before_connecting() {
        for args in [
            vec![],
            vec!["release"],
            vec!["unknown", "host"],
            vec!["release", "boat:vm-1"],
            vec!["replace", "host", "extra"],
        ] {
            let args: Vec<_> = args.into_iter().map(String::from).collect();
            assert_eq!(
                super::hosted_fence_probe_main(&args).await,
                super::EXIT_USAGE
            );
        }
    }
}

pub async fn attach_main(args: &[String]) -> u8 {
    let valid = |args: &[String]| matches!(parse_attach_args(args), Ok(Some(_)));
    let args = match job_id::complete("attach", args, valid).await {
        Ok(args) => args,
        Err(status) => return status,
    };
    let args = match parse_attach_args(&args) {
        Ok(Some(args)) => args,
        Ok(None) => {
            return Command::Attach.report(&Command::Attach.help());
        }
        Err(message) => return Command::Attach.usage_error(message),
    };
    let found = local_reattach_secret(
        args.job_id,
        args.secret_file.as_deref(),
        std::io::stdin().lock(),
    );
    if let Some(message) = missing_secret(args.job_id, args.secret_file.as_deref(), &found) {
        eprintln!("ck motor attach: {message}");
        return EXIT_USAGE;
    }
    let workspace = match std::env::current_dir() {
        Ok(path) => path,
        Err(_) => {
            eprintln!("ck motor attach: current directory unavailable");
            return EXIT_USAGE;
        }
    };
    let mut interrupts = match interrupts() {
        Ok(interrupts) => interrupts,
        Err(_) => {
            eprintln!("ck motor attach: signal handlers unavailable");
            return EXIT_UNKNOWN;
        }
    };
    let mut recovery = reattach::Wait::new();
    let mut err = std::io::stderr();
    let client = if args.status {
        let connect = SubcClient::connect_for_attach(&workspace);
        match reattach::or_interrupted(&mut interrupts, connect).await {
            None => return reattach::interrupted(&args, &mut err),
            Some(Ok(client)) => client,
            Some(Err(failure)) => return attach_failure(failure, "attach", &mut err),
        }
    } else {
        let connect = || async {
            SubcConsumer::connect_default(ConsumerOptions::default())
                .await
                .map_err(reattach::daemon_connect_error)
        };
        match recovery.reach(connect, &mut err, &mut interrupts).await {
            None => return reattach::interrupted(&args, &mut err),
            Some(Ok(consumer)) => SubcClient::with_consumer(&workspace, consumer),
            Some(Err(failure)) => {
                return initial_reattach_failure(failure, &args, &recovery, &mut err)
            }
        }
    };
    drive_attach_inner(
        &client,
        &args,
        found,
        recovery,
        &mut console::Console::new(std::io::stdout()),
        &mut console::Console::new(std::io::stderr()),
        &mut interrupts,
    )
    .await
}

pub async fn cancel_main(args: &[String]) -> u8 {
    if let Some(status) = cancel_any::run(args).await {
        return status;
    }
    let valid = |args: &[String]| matches!(parse_cancel_args(args), Ok(Some(_)));
    let args = match job_id::complete("cancel", args, valid).await {
        Ok(args) => args,
        Err(status) => return status,
    };
    let args = match parse_cancel_args(&args) {
        Ok(Some(args)) => args,
        Ok(None) => {
            return Command::Cancel.report(&Command::Cancel.help());
        }
        Err(message) => return Command::Cancel.usage_error(message),
    };
    let found = local_reattach_secret(
        args.job_id,
        args.secret_file.as_deref(),
        std::io::stdin().lock(),
    );
    if let Some(message) = missing_secret(args.job_id, args.secret_file.as_deref(), &found) {
        let hint = operator::any_hint();
        eprintln!("ck motor cancel: {message}{hint}; no cancel sent");
        return EXIT_USAGE;
    }
    let workspace = match std::env::current_dir() {
        Ok(path) => path,
        Err(_) => {
            eprintln!("ck motor cancel: current directory unavailable");
            return EXIT_USAGE;
        }
    };
    let client = match SubcClient::connect_for_attach(&workspace).await {
        Ok(client) => client,
        Err(failure) => return attach_failure(failure, "cancel", &mut std::io::stderr()),
    };
    drive_cancel(
        &client,
        &args,
        &found.secret,
        found.saved_file,
        &mut std::io::stdout().lock(),
        &mut std::io::stderr(),
    )
    .await
}

/// One message for each signal to stop, so that it cancels the job instead of
/// abandoning it. A closed window isn't one of them.
fn interrupts() -> std::io::Result<mpsc::Receiver<()>> {
    let mut signals = crate::stop_signals::StopSignals::listen_in_terminal()?;
    let (tx, rx) = mpsc::channel(4);
    tokio::spawn(
        async move { while signals.recv().await.is_some() && tx.send(()).await.is_ok() {} },
    );
    Ok(rx)
}

#[cfg(test)]
mod tests {
    #[test]
    fn submit_classifies_pre_job_module_refusals_as_not_sent() {
        use super::*;

        for code in [
            "boat_only_ineligible",
            "motor_route_not_admitted",
            "motor_op_not_permitted_for_principal",
        ] {
            let body: subc_protocol::ErrorBody =
                serde_json::from_value(json!({"code": code, "message": "refused"})).unwrap();
            assert!(
                matches!(
                    submit_error(CallError::Module(body), "motor"),
                    SubmitError::NotSent(_)
                ),
                "{code} must be refused before start"
            );
        }
        for code in ["motor_hosted_test_unavailable", "some_other_error"] {
            let body: subc_protocol::ErrorBody =
                serde_json::from_value(json!({"code": code, "message": "failure"})).unwrap();
            assert!(matches!(
                submit_error(CallError::Module(body), "motor"),
                SubmitError::Unknown(_)
            ));
        }
    }

    #[test]
    fn daemon_errors_preserve_only_missing_claimants_as_retryable() {
        use super::*;
        let missing = CallError::CapabilityUnprovided {
            capability: crate::module::CAPABILITY.into(),
        };
        assert!(matches!(
            connection_error(missing),
            SubmitError::CapabilityUnavailable(_)
        ));
        let missing: subc_protocol::ErrorBody = serde_json::from_value(
            json!({"code":"capability_unprovided", "message":"no claimant"}),
        )
        .unwrap();
        assert!(matches!(
            connection_error(CallError::Module(missing)),
            SubmitError::CapabilityUnavailable(_)
        ));
        let error =
            CallError::OutcomeUnknown(Box::new(std::io::Error::other("route closed by subc")));
        assert_eq!(
            stream_failure(error).code.as_deref(),
            Some("outcome_unknown")
        );
    }

    #[test]
    fn route_open_refused_while_motor_is_replaced_keeps_waiting() {
        use super::*;
        use subc_client_rs::NotSentCause;
        let refused = |code: &str| Some(NotSentCause::RouteOpenRefused { code: code.into() });
        // A placement swap drains the module first; the daemon then refuses
        // route.open with target_unavailable until the new build is up.
        for code in ["target_unavailable", "module_reloading", "module_warming"] {
            assert!(route_open_refusal_is_transient(refused(code)), "{code}");
        }
        assert!(!route_open_refusal_is_transient(refused("unknown_module")));
        assert!(!route_open_refusal_is_transient(Some(
            NotSentCause::BeforeQueue
        )));
        assert!(!route_open_refusal_is_transient(None));
    }

    #[tokio::test(start_paused = true)]
    async fn capability_wait_does_not_retry_other_refusals_or_unknown_outcomes() {
        use super::*;
        for unknown in [false, true] {
            let mut attempts = 0;
            let mut err = Vec::new();
            let start = Instant::now();
            let result = wait_for_motor(
                || {
                    attempts += 1;
                    std::future::ready(Err::<(), _>(if unknown {
                        SubmitError::Unknown("transport failure".into())
                    } else {
                        SubmitError::NotSent("capability_ambiguous".into())
                    }))
                },
                &mut err,
            )
            .await;
            assert!(result.is_err());
            assert_eq!(attempts, 1);
            assert_eq!(start.elapsed(), Duration::ZERO);
            assert!(err.is_empty());
        }
    }

    #[test]
    fn secret_file_is_private_new_and_never_overwrites() {
        use crate::local_files::test_support::{assert_private, link};
        let scratch = cortexkit_test_support::ScratchDir::new("motor-cli-secret");
        let path = scratch.join("secret");
        let mut file = super::SecretFile::create(&path).unwrap();
        file.save(&"a".repeat(64)).unwrap();
        assert_private(&path);
        assert_eq!(
            super::SecretFile::create(&path).err().unwrap().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}\n", "a".repeat(64))
        );
        let linked = scratch.join("link");
        link(&path, &linked);
        assert!(super::SecretFile::create(&linked).is_err());
    }

    #[test]
    fn default_secret_file_is_private_and_attachable_by_job_id() {
        use crate::local_files::test_support::{assert_private, link};

        let scratch = cortexkit_test_support::ScratchDir::new("motor-default-secret");
        let directory = super::prepare_default_secret_directory_under(scratch.path()).unwrap();
        assert_private(&directory);
        let job_id = motor_protocol::Uuid::now_v7();
        let secret = "d".repeat(64);
        let mut file = super::SecretFile::create_default(&directory, job_id).unwrap();
        file.save(&secret).unwrap();
        assert_private(&file.path);

        // `ck motor attach` and `ck motor cancel` without --secret-file find
        // this file by the job ID.
        let found = super::reattach_secret(job_id, None, &b""[..], |id| {
            super::SecretFile::open_default(&directory, id)
        });
        assert_eq!(found.secret, secret);
        assert_eq!(found.default_file, Some(file.path.clone()));
        assert!(found.saved_file.is_some());

        let linked_id = motor_protocol::Uuid::now_v7();
        let linked = super::default_secret_path(&directory, linked_id);
        link(&file.path, &linked);
        assert!(super::SecretFile::create_default(&directory, linked_id).is_err());
    }

    #[test]
    fn missing_secret_names_the_secret_file_instead_of_sending_an_empty_secret() {
        let job_id = motor_protocol::Uuid::now_v7();
        // A job started with --secret-file has no saved copy, so without the
        // same path and with empty stdin the lookup finds nothing.
        let found = super::reattach_secret(job_id, None, &b""[..], |_| None);
        let message = super::missing_secret(job_id, None, &found).unwrap();
        assert!(message.contains(&job_id.to_string()), "{message}");
        assert!(message.contains("--secret-file"), "{message}");

        let path = std::path::Path::new("/nonexistent/job.secret");
        let found = super::reattach_secret(job_id, Some(path), &b""[..], |_| None);
        let message = super::missing_secret(job_id, Some(path), &found).unwrap();
        assert!(message.contains("/nonexistent/job.secret"), "{message}");

        let found = super::reattach_secret(job_id, None, &b"secret\n"[..], |_| None);
        assert_eq!(super::missing_secret(job_id, None, &found), None);
    }

    #[test]
    fn default_secret_sweep_removes_only_expired_job_files() {
        use std::fs::FileTimes;

        let scratch = cortexkit_test_support::ScratchDir::new("motor-secret-sweep");
        let directory = super::prepare_default_secret_directory_under(scratch.path()).unwrap();
        let expired = motor_protocol::Uuid::now_v7();
        let current = motor_protocol::Uuid::now_v7();
        let expired_path = super::default_secret_path(&directory, expired);
        let current_path = super::default_secret_path(&directory, current);
        std::fs::write(&expired_path, "old\n").unwrap();
        std::fs::write(&current_path, "new\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&expired_path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(
                std::time::SystemTime::now()
                    - super::JOB_SECRET_RETENTION
                    - std::time::Duration::from_secs(1),
            ))
            .unwrap();

        super::sweep_default_secrets(&directory).unwrap();
        assert!(!expired_path.exists());
        assert!(current_path.exists());
    }

    #[test]
    fn concurrent_secret_sweeps_never_fail_on_files_another_sweep_removed() {
        // Runs started together (a gate's Linux, Windows and macOS jobs) each
        // sweep the shared directory; a file one removes must not fail another.
        let scratch = cortexkit_test_support::ScratchDir::new("motor-cli-secret-race");
        let directory = super::prepare_default_secret_directory_under(scratch.path()).unwrap();
        for round in 0..20 {
            for _ in 0..200 {
                let path = super::default_secret_path(&directory, motor_protocol::Uuid::now_v7());
                std::fs::write(&path, "old\n").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_times(std::fs::FileTimes::new().set_modified(
                        std::time::SystemTime::now()
                            - super::JOB_SECRET_RETENTION
                            - std::time::Duration::from_secs(1),
                    ))
                    .unwrap();
            }
            let results: Vec<_> = std::thread::scope(|scope| {
                (0..8)
                    .map(|_| scope.spawn(|| super::sweep_default_secrets(&directory)))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .map(|handle| handle.join().unwrap())
                    .collect()
            });
            for result in results {
                result.unwrap_or_else(|error| panic!("round {round}: {error}"));
            }
            assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        }
    }

    #[test]
    fn attach_never_accepts_an_argv_secret_or_echoes_it() {
        let id = motor_protocol::Uuid::now_v7().to_string();
        let secret = "a".repeat(64);
        for args in [
            vec![id.clone(), secret.clone()],
            vec![id.clone(), "--secret".into(), secret.clone()],
            vec![id.clone(), format!("--secret={secret}")],
        ] {
            let error = super::parse_attach_args(&args).unwrap_err();
            assert!(!error.contains(&secret));
        }
        let args = vec![id, "--status".into(), "--secret-file=key".into()];
        let args = super::parse_attach_args(&args).unwrap().unwrap();
        assert!(args.status);
        assert_eq!(args.secret_file.unwrap(), std::path::Path::new("key"));
        assert_eq!(super::read_secret(format!("{secret}\n").as_bytes()), secret);
        assert_eq!(super::read_secret(&b""[..]), "");
    }
    #[test]
    fn cancel_never_accepts_an_argv_secret_or_echoes_it() {
        let id = Uuid::now_v7().to_string();
        let secret = "b".repeat(64);
        for args in [
            vec![id.clone(), secret.clone()],
            vec![id.clone(), "--secret".into(), secret.clone()],
            vec![id.clone(), format!("--secret={secret}")],
        ] {
            let error = parse_cancel_args(&args).unwrap_err();
            assert!(!error.contains(&secret));
        }
        let words = |values: &[&str]| values.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(parse_cancel_args(&words(&[])).is_err());
        assert!(parse_cancel_args(&words(&["not-a-job-id"])).is_err());
        assert!(parse_cancel_args(&words(&["--help"])).unwrap().is_none());
        let args = parse_cancel_args(&words(&[&id, "--secret-file=key"]))
            .unwrap()
            .unwrap();
        assert!(!args.force);
        assert_eq!(args.secret_file.unwrap(), Path::new("key"));
        for values in [vec!["--force", &id], vec![&id, "--force"]] {
            assert!(parse_cancel_args(&words(&values)).unwrap().unwrap().force);
        }
        assert!(parse_cancel_args(&words(&[&id, "--force", "--force"])).is_err());
        // The usage ck prints must list every verb, cancel included.
        let help = Command::Top.help();
        for verb in ["run", "attach JOB_ID", "cancel JOB_ID", "hosted-check"] {
            assert!(
                help.contains(&format!(" ck motor {verb}")),
                "top help is missing {verb}"
            );
        }
    }

    #[test]
    fn cancel_line_names_each_way_a_job_can_have_ended() {
        let id = Uuid::now_v7();
        let terminal = |outcome, killed| {
            let mut terminal = TerminalRecord::new(id, outcome, 0, 0, 0);
            terminal.killed = killed;
            terminal
        };
        assert_eq!(
            describe_outcome(&terminal(Outcome::Exit { code: 17 }, None)),
            format!("exit 17 (job_id={id})")
        );
        assert_eq!(
            describe_outcome(&terminal(Outcome::Signal { signal: 9 }, None)),
            format!("killed by signal 9 (job_id={id})")
        );
        assert_eq!(
            describe_outcome(&terminal(Outcome::Exit { code: 1 }, Some(Killed::Deadline))),
            format!("reached its timeout (job_id={id})")
        );
        assert_eq!(
            describe_outcome(&terminal(Outcome::Cancelled, None)),
            format!("cancelled (job_id={id})")
        );
        assert!(describe_outcome(&terminal(
            Outcome::RefusedBeforeStart {
                reason: motor_protocol::RefusalReason::RequestRejected
            },
            None
        ))
        .starts_with("refused before start: RequestRejected"));
    }

    #[test]
    fn run_accepts_secret_file_without_putting_secret_in_arguments() {
        let words: Vec<String> = ["--secret-file", "job.key", "--", "true"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert!(super::parse_args(&words).is_ok());
    }
    use super::*;
    use motor_protocol::RefusalReason;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn command_line_one_word_is_verbatim() {
        let command = "cargo test -p x 2>&1 | grep 'FAILED'";
        assert_eq!(command_line(&[command.into()]), command);
    }

    #[test]
    fn command_line_plain_words_stay_readable() {
        assert_eq!(
            command_line(&words("cargo test -p x _@%+=:,./-")),
            "cargo test -p x _@%+=:,./-"
        );
    }

    #[cfg(unix)]
    fn bash_argv(command: &str) -> Vec<String> {
        let output = std::process::Command::new("bash")
            .args([
                "-c",
                &format!("set -- {command}\nfor word; do printf '%s\\0' \"$word\"; done"),
            ])
            .output()
            .expect("bash must be available to check argv round-trips");
        assert!(
            output.status.success(),
            "bash failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn command_line_sh_c_round_trips_through_bash() {
        let command = command_line(&["sh".into(), "-c".into(), "a | b".into()]);
        assert_eq!(bash_argv(&command), ["sh", "-c", "a | b"]);
        assert_eq!(command, "sh -c 'a | b'");
    }

    #[cfg(unix)]
    #[test]
    fn command_line_special_word_round_trips_through_bash() {
        let command = command_line(&["echo".into(), r"it's $value\path".into()]);
        assert_eq!(bash_argv(&command), ["echo", r"it's $value\path"]);
        assert_eq!(command, r"echo 'it'\''s $value\path'");
    }

    #[cfg(unix)]
    #[test]
    fn command_line_empty_word_round_trips_through_bash() {
        let command = command_line(&["printf".into(), "".into()]);
        assert_eq!(bash_argv(&command), ["printf", ""]);
        assert_eq!(command, "printf ''");
    }

    #[test]
    fn arguments_map_onto_the_run_request_fields() {
        let Ok(Invocation::Run(args)) = parse_args(&words(
            "--vcpus 4 --memory 16 --sibling /a --sibling=/b --env CI=1 --env RUSTFLAGS=-D=warnings --timeout=90 --cwd /w --record-file=/evidence.jsonl -- cargo test -p x",
        )) else {
            panic!("expected a run")
        };
        assert_eq!(
            args,
            RunArgs {
                vcpus: Some(4),
                memory_mib: Some(16384),
                net: false,
                platform: None,
                siblings: vec!["/a".into(), "/b".into()],
                env: [("CI", "1"), ("RUSTFLAGS", "-D=warnings")]
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect(),
                timeout: 90,
                queue_wait_limit_s: None,
                cwd: Some("/w".into()),
                command: words("cargo test -p x"),
                secret_file: None,
                record_file: Some("/evidence.jsonl".into()),
                return_paths: Vec::new(),
                return_max_bytes: None,
                allow_spill: false,
                hosted: false,
                boat_only: false,
                placement: None,
            }
        );
        assert_eq!(command_line(&args.command), "cargo test -p x");
    }

    #[test]
    fn defaults_send_a_timeout_and_leave_vcpus_to_the_runner() {
        let Ok(Invocation::Run(args)) = parse_args(&words("-- true")) else {
            panic!("expected a run")
        };
        assert_eq!(args.timeout, DEFAULT_TIMEOUT_SECS);
        assert_eq!(args.vcpus, None);
        assert_eq!(args.memory_mib, None);
        assert!(!args.net);
        assert!(!args.allow_spill);
        let Ok(Invocation::Run(args)) = parse_args(&words("--allow-spill -- true")) else {
            panic!("expected a run")
        };
        assert!(args.allow_spill);
        assert!(!args.hosted);
        let Ok(Invocation::Run(args)) = parse_args(&words("--hosted -- true")) else {
            panic!("expected a run")
        };
        assert!(args.hosted && !args.allow_spill);
        assert_eq!(
            parse_args(&words("--hosted --allow-spill -- true")),
            Err("--hosted and --allow-spill cannot be combined".into())
        );
        assert!(args.env.is_empty() && args.siblings.is_empty());
        // Everything after -- belongs to the command, options included.
        let Ok(Invocation::Run(args)) = parse_args(&words("-- ls --help")) else {
            panic!("expected a run")
        };
        assert_eq!(command_line(&args.command), "ls --help");
    }

    #[test]
    fn boat_only_cli_checks_network_and_local_spill_timeout_before_submission() {
        for command in ["--boat-only --net -- true", "--net --boat-only -- true"] {
            assert!(parse_args(&words(command))
                .unwrap_err()
                .contains("network-free"));
        }
        let timeout = format!(
            "--boat-only --timeout {} -- true",
            crate::hosted::BOAT_MAX_TIMEOUT_S + 1
        );
        assert!(parse_args(&words(&timeout))
            .unwrap_err()
            .contains("timeout"));
        let Ok(Invocation::Run(args)) = parse_args(&words("--boat-only --timeout 3601 -- true"))
        else {
            panic!("the broker owns its configured Boat timeout")
        };
        assert!(args.boat_only);
        assert!(!args.hosted && !args.allow_spill);
    }

    #[test]
    fn net_flag_sends_outbound_network_and_default_omits_it() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-net");
        crate::snapshot::git(scratch.path(), &["init", "--quiet"]).unwrap();
        for net in [false, true] {
            let mut words = vec!["--cwd".to_owned(), scratch.path().display().to_string()];
            if net {
                words.push("--net".into());
            }
            words.extend(["--".into(), "true".into()]);
            let Ok(Invocation::Run(args)) = parse_args(&words) else {
                panic!("expected a run")
            };
            assert_eq!(args.net, net);
            let request = build_request(&args).unwrap();
            let params = serde_json::to_value(&request).unwrap();
            if net {
                assert_eq!(request.network, Some(motor_protocol::Network::Outbound));
                assert_eq!(params["network"], "outbound");
            } else {
                assert_eq!(request.network, None);
                assert!(params.get("network").is_none(), "{params}");
            }
        }
    }

    #[test]
    fn memory_accepts_whole_gib_in_spaced_and_inline_options() {
        for (option, memory_mib) in [
            ("--memory 1", 1024),
            ("--memory=16", 16384),
            ("--memory 256", 262144),
        ] {
            let Ok(Invocation::Run(args)) = parse_args(&words(&format!("{option} -- true"))) else {
                panic!("expected a run for {option}")
            };
            assert_eq!(args.memory_mib, Some(memory_mib));
        }
    }

    #[tokio::test]
    async fn malformed_memory_values_are_usage_errors() {
        for value in [
            "0",
            "-1",
            "1.5",
            "many",
            "18014398509481984",
            "18446744073709551616",
        ] {
            let input = words(&format!("--memory {value} -- true"));
            assert_eq!(
                parse_args(&input),
                Err(format!(
                    "--memory needs a positive integer in GiB, got {value:?}"
                ))
            );
            assert_eq!(
                main_checked(&input, &crate::wsl::Checks::default()).await,
                EXIT_USAGE
            );
        }
        assert_eq!(
            parse_args(&words("--memory")),
            Err("--memory needs a value".into())
        );
    }

    #[test]
    fn memory_flag_sets_mib_on_the_run_request() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-memory");
        crate::snapshot::git(scratch.path(), &["init", "--quiet"]).unwrap();
        for options in [
            "--memory 16 -- true",
            "--memory 16 --platform linux -- true",
        ] {
            let mut input = vec!["--cwd".into(), scratch.path().display().to_string()];
            input.extend(words(options));
            let Ok(Invocation::Run(args)) = parse_args(&input) else {
                panic!("expected a run")
            };
            let request = build_request(&args).unwrap();
            assert_eq!(request.memory_mib, Some(16384));
            let params = serde_json::to_value(&request).unwrap();
            assert_eq!(params["memory_mib"], 16384);
        }
    }

    #[test]
    fn omitted_memory_keeps_legacy_request_bytes() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-memory-omitted");
        let root = canonicalize(scratch.path()).unwrap();
        crate::snapshot::git(&root, &["init", "--quiet"]).unwrap();
        let Ok(Invocation::Run(args)) = parse_args(&[
            "--cwd".into(),
            root.display().to_string(),
            "--".into(),
            "true".into(),
        ]) else {
            panic!("expected a run")
        };
        let request = build_request(&args).unwrap();
        let bytes = serde_json::to_vec(&request).unwrap();
        let params: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(params.get("memory_mib").is_none(), "{params}");
        let key = root.to_str().unwrap();
        let legacy = RunRequest::new(key, key, key, "true")
            .with_timeout(DEFAULT_TIMEOUT_SECS)
            .with_return_max_bytes(motor_protocol::RETURN_MAX_BYTES);
        assert_eq!(bytes, serde_json::to_vec(&legacy).unwrap());
    }

    #[test]
    fn queue_wait_accepts_positive_seconds_in_spaced_and_inline_options() {
        for (option, seconds) in [
            ("--queue-wait 1", 1),
            ("--queue-wait=1800", 1800),
            ("--queue-wait 7200", 7200),
        ] {
            let Ok(Invocation::Run(args)) = parse_args(&words(&format!("{option} -- true"))) else {
                panic!("expected a run for {option}")
            };
            assert_eq!(args.queue_wait_limit_s, Some(seconds));
        }
        let help = Command::Run.help();
        assert!(help.contains("\n  --queue-wait N  "));
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains("--queue-wait N seconds the job may wait for a runner before it is refused (default 43200)"));
    }

    #[tokio::test]
    async fn malformed_queue_wait_values_are_usage_errors() {
        for value in ["0", "-1", "1.5", "many"] {
            let input = words(&format!("--queue-wait {value} -- true"));
            assert_eq!(
                parse_args(&input),
                Err(format!(
                    "--queue-wait needs a positive number of seconds, got {value:?}"
                ))
            );
            assert_eq!(
                main_checked(&input, &crate::wsl::Checks::default()).await,
                EXIT_USAGE
            );
        }
        assert_eq!(
            parse_args(&words("--queue-wait")),
            Err("--queue-wait needs a value".into())
        );
    }

    #[test]
    fn queue_wait_flag_reaches_the_run_request() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-queue-wait");
        crate::snapshot::git(scratch.path(), &["init", "--quiet"]).unwrap();
        let Ok(Invocation::Run(args)) = parse_args(&[
            "--cwd".into(),
            scratch.path().display().to_string(),
            "--queue-wait".into(),
            "7200".into(),
            "--".into(),
            "true".into(),
        ]) else {
            panic!("expected a run")
        };
        let request = build_request(&args).unwrap();
        assert_eq!(request.queue_wait_limit_s, Some(7200));
        let params = serde_json::to_value(&request).unwrap();
        assert_eq!(params["queue_wait_limit_s"], 7200);
    }

    #[test]
    fn omitted_queue_wait_leaves_the_request_field_absent() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-queue-wait-omitted");
        let root = canonicalize(scratch.path()).unwrap();
        crate::snapshot::git(&root, &["init", "--quiet"]).unwrap();
        let Ok(Invocation::Run(args)) = parse_args(&[
            "--cwd".into(),
            root.display().to_string(),
            "--".into(),
            "true".into(),
        ]) else {
            panic!("expected a run")
        };
        assert_eq!(args.queue_wait_limit_s, None);
        let request = build_request(&args).unwrap();
        assert_eq!(request.queue_wait_limit_s, None);
        let params = serde_json::to_value(&request).unwrap();
        assert!(params.get("queue_wait_limit_s").is_none(), "{params}");
    }

    #[test]
    fn rustup_toolchain_flag_reaches_the_run_request() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-rustup-toolchain");
        crate::snapshot::git(scratch.path(), &["init", "--quiet"]).unwrap();
        let Ok(Invocation::Run(args)) = parse_args(&[
            "--cwd".into(),
            scratch.path().display().to_string(),
            "--env".into(),
            "RUSTUP_TOOLCHAIN=1.100.0".into(),
            "--".into(),
            "true".into(),
        ]) else {
            panic!("expected a run")
        };
        assert_eq!(
            build_request(&args).unwrap().env["RUSTUP_TOOLCHAIN"],
            "1.100.0"
        );
    }

    #[test]
    fn local_request_error_subprocess() {
        let Ok(case) = std::env::var("MOTOR_TEST_LOCAL_REQUEST_ERROR") else {
            return;
        };
        let input = match case.as_str() {
            "env" => words("--env CKE2E_CHAOS_FOUNDATION_LINUX=required -- true"),
            "timeout" => words("--timeout 7201 -- true"),
            _ => panic!("unknown local error case"),
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        std::process::exit(i32::from(
            runtime.block_on(main_checked(&input, &crate::wsl::Checks::default())),
        ));
    }

    fn assert_local_request_error(case: &str, detail: &str) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::tests::local_request_error_subprocess",
                "--nocapture",
            ])
            .env("MOTOR_TEST_LOCAL_REQUEST_ERROR", case)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(i32::from(EXIT_USAGE)));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.starts_with("ck motor run: "), "{stderr}");
        assert!(stderr.contains(detail), "{stderr}");
        assert!(!stderr.contains("refused before start"), "{stderr}");
    }

    #[test]
    fn disallowed_env_is_a_local_usage_error() {
        assert_local_request_error("env", "CKE2E_CHAOS_FOUNDATION_LINUX is not forwarded");
    }

    #[test]
    fn excessive_timeout_is_a_local_usage_error() {
        assert_local_request_error("timeout", "7200");
    }

    #[tokio::test]
    async fn runner_owned_cargo_offline_is_refused_before_submission() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-cargo-offline-refusal");
        let record_file = scratch.path().join("record.jsonl");
        let input = vec![
            "--net".into(),
            "--env".into(),
            "CARGO_NET_OFFLINE=false".into(),
            "--cwd".into(),
            scratch.path().join("missing").display().to_string(),
            "--record-file".into(),
            record_file.display().to_string(),
            "--".into(),
            "cargo".into(),
            "build".into(),
        ];
        let Ok(Invocation::Run(args)) = parse_args(&input) else {
            panic!("expected a run")
        };
        assert_eq!(
            build_request(&args).unwrap_err(),
            "the Linux runner controls CARGO_NET_OFFLINE: offline jobs get true, and online jobs leave it unset so the project's Cargo configuration applies; set it inside the command to override Cargo's setting"
        );
        assert_eq!(
            main_checked(&input, &crate::wsl::Checks::default()).await,
            EXIT_USAGE
        );
        assert!(!record_file.exists());
    }

    #[tokio::test]
    async fn refused_explicit_env_fails_before_request_or_upload() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-env-refusal");
        for name in [
            "HOME",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "USER",
            "LOGNAME",
            "SHELL",
            "TMPDIR",
            "TMP",
            "TEMP",
            "PATH",
            "RUSTUP_DIST_SERVER",
            "RUST_TOKEN",
            "CARGO_SECRET",
            "NEXTEST_PASSWORD",
            "RUST_API_KEY",
            "RUST_CREDENTIAL",
        ] {
            let secret_file = scratch.path().join(format!("{name}.secret"));
            let record_file = scratch.path().join(format!("{name}.jsonl"));
            // No checkout exists: an env refusal must precede even reading sources,
            // and therefore cannot reach the connection, submission or upload path.
            let input = vec![
                "--env".into(),
                format!("{name}=private-value"),
                "--cwd".into(),
                scratch.path().join("missing").display().to_string(),
                "--secret-file".into(),
                secret_file.display().to_string(),
                "--record-file".into(),
                record_file.display().to_string(),
                "--".into(),
                "true".into(),
            ];
            let Ok(Invocation::Run(args)) = parse_args(&input) else {
                panic!("expected a run")
            };
            assert_eq!(build_request(&args).unwrap_err(), env_names::refusal(name));
            assert_eq!(
                main_checked(&input, &crate::wsl::Checks::default()).await,
                EXIT_USAGE
            );
            assert!(!secret_file.exists());
            assert!(!record_file.exists());
        }
    }

    #[test]
    fn run_help_explains_generated_files_and_keeps_secrets_out_of_the_job() {
        let help = Command::Run.help();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains("Source files in the snapshot are read-only by default"));
        assert!(help.contains("--return-path with the file's absolute path to make it writable"));
        assert!(help.contains("Do not put secrets in the command"));
        assert!(!help.contains("set it inside the command instead"));
    }

    #[test]
    fn run_help_distinguishes_the_hosted_probe_from_a_queued_build() {
        let help = Command::Run.help();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains("--hosted operator probe:"));
        assert!(help.contains("fail without waiting, even with --queue-wait"));
        assert!(help.contains("Omit --hosted to queue normally."));
    }

    #[test]
    fn help_distinguishes_the_linux_memory_reservation_from_the_limit() {
        let help = Command::Run.help();
        assert!(help.contains("\n  --memory N  "));
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains("--memory N Linux: memory to reserve in GiB (server default if omitted). The job may use extra memory when available. Windows: minimum job VM size in GiB. macOS: up to 6 GiB; always reserves the 6 GiB VM."));
    }

    #[test]
    fn run_passes_help_and_json_flags_after_the_delimiter_to_the_job() {
        let args = ["--", "program", "--help", "-h", "--json"].map(str::to_owned);
        let Invocation::Run(run) = parse_args(&args).unwrap() else {
            panic!("expected a run, not CLI help");
        };
        assert_eq!(run.command, ["program", "--help", "-h", "--json"]);
    }

    #[test]
    fn return_paths_cli_options_are_repeatable_and_merge_into_direct_request() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-repeatable-returns");
        let root = canonicalize(scratch.path()).unwrap();
        crate::snapshot::git(&root, &["init", "-q"]).unwrap();
        let paths = vec![
            root.join("one").display().to_string(),
            root.join("two").display().to_string(),
        ];
        let Ok(Invocation::Run(args)) = parse_args(&[
            "--cwd".into(),
            root.display().to_string(),
            "--return-path".into(),
            paths[0].clone(),
            format!("--return-path={}", paths[1]),
            "--return-max-bytes".into(),
            "1".into(),
            "--".into(),
            "true".into(),
        ]) else {
            panic!("expected run")
        };
        assert_eq!(args.return_paths, paths);
        assert_eq!(args.return_max_bytes, Some(1));
        let key = root.to_str().unwrap();
        let request = RunRequest::new(key, key, key, "true");
        let params = crate::ReturnOptions {
            return_paths: args.return_paths,
            return_max_bytes: args.return_max_bytes.unwrap(),
            return_chunked: false,
        }
        .params(&request);
        assert_eq!(params["return_paths"], json!(paths));
        assert_eq!(params["return_max_bytes"], 1);
        assert_eq!(params["command"], "true");
        let empty = crate::ReturnOptions::default().params(&request);
        assert!(empty.get("return_paths").is_none());
        assert!(empty.get("return_max_bytes").is_none());
        assert!(parse_args(&words("--return-max-bytes -1 -- true")).is_err());
    }

    #[test]
    fn malformed_arguments_are_usage_errors() {
        for line in [
            "true",
            "--vcpus 0 -- true",
            "--vcpus x -- true",
            "--timeout 0 -- true",
            "--env NOEQUALS -- true",
            "--env =v -- true",
            "--bogus -- true",
            "--net=true -- true",
            "--",
            "--timeout",
        ] {
            assert!(parse_args(&words(line)).is_err(), "{line:?}");
        }
        assert_eq!(parse_args(&words("--help")), Ok(Invocation::Help));
    }

    #[test]
    fn the_local_timeout_check_uses_the_modules_message() {
        assert_eq!(
            direct_timeout_refusal(
                Some(DEFAULT_TIMEOUT_SECS),
                DEFAULT_DIRECT_EXEC_MAX_TIMEOUT_SECS
            ),
            None
        );
        let message = direct_timeout_refusal(Some(7201), DEFAULT_DIRECT_EXEC_MAX_TIMEOUT_SECS)
            .expect("over the cap");
        assert!(
            message.starts_with("timeout 7201 seconds exceeds the direct-job cap of 7200 seconds")
        );
    }

    #[test]
    fn exit_codes_follow_the_documented_table() {
        let id = Uuid::now_v7();
        let terminal = |outcome| TerminalRecord::new(id, outcome, 0, 0, 0);
        let killed = |outcome, how| {
            let mut t = terminal(outcome);
            t.killed = Some(how);
            t
        };
        for (record, code) in [
            (terminal(Outcome::Exit { code: 0 }), 0),
            (terminal(Outcome::Exit { code: 3 }), 3),
            (terminal(Outcome::Signal { signal: 9 }), 137),
            (
                killed(Outcome::Signal { signal: 15 }, Killed::Deadline),
                EXIT_TIMEOUT,
            ),
            (
                killed(Outcome::Exit { code: 0 }, Killed::Deadline),
                EXIT_TIMEOUT,
            ),
            (
                killed(Outcome::Signal { signal: 15 }, Killed::Cancel),
                EXIT_CANCELLED,
            ),
            (terminal(Outcome::Cancelled), EXIT_CANCELLED),
            (
                terminal(Outcome::RefusedBeforeStart {
                    reason: RefusalReason::RunnerFull,
                }),
                EXIT_REFUSED,
            ),
            (terminal(Outcome::OutcomeUnknown), EXIT_UNKNOWN),
            (terminal(Outcome::HistoryExpired), EXIT_UNKNOWN),
        ] {
            assert_eq!(exit_code(&record), code, "{record:?}");
        }
        let codes = [
            EXIT_REFUSED,
            EXIT_UNKNOWN,
            EXIT_TIMEOUT,
            EXIT_CANCELLED,
            EXIT_USAGE,
            EXIT_OUTPUT_INCOMPLETE,
        ];
        // Distinct, nonzero, and above every 128+signal status.
        assert!(codes.iter().all(|code| *code > 128 + 64));
        assert_eq!(
            codes
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            codes.len()
        );
    }

    #[test]
    fn the_command_exiting_with_a_reserved_code_is_not_reported_as_one() {
        let mut err = Vec::new();
        let terminal = TerminalRecord::new(
            Uuid::now_v7(),
            Outcome::Exit {
                code: EXIT_TIMEOUT.into(),
            },
            0,
            0,
            0,
        );
        assert_eq!(settle(&terminal, &mut err), EXIT_TIMEOUT);
        assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    }

    #[test]
    fn a_lost_result_says_when_nothing_is_running_any_more() {
        let id = Uuid::now_v7();
        let lost = TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0);
        for (terminal, ended) in [(lost.clone(), false), (lost.with_execution_ended(), true)] {
            let mut err = Vec::new();
            assert_eq!(settle(&terminal, &mut err), EXIT_UNKNOWN);
            let text = String::from_utf8(err).unwrap();
            assert!(text.contains("outcome unknown"), "{text}");
            assert!(text.contains(&id.to_string()), "{text}");
            assert_eq!(
                text.contains("Nothing of the job is still running"),
                ended,
                "{text}"
            );
        }
    }

    #[test]
    fn a_server_memory_stop_is_reported_but_a_job_limit_stop_is_left_to_the_runner() {
        let id = Uuid::now_v7();
        let killed = TerminalRecord::new(id, Outcome::Signal { signal: 9 }, 0, 0, 0)
            .with_memory_peak_working_mib(6486)
            .with_memory_stated_mib(6144);
        for (cause, line) in [
            (
                "host_pressure",
                format!("ck motor run: job_id={id} was stopped because the server ran short of memory, not by its own limit (peak memory observed: 6486 MiB; reserved: 6144 MiB); rerun it as is\n"),
            ),
            (
                "host_oom",
                format!("ck motor run: job_id={id} was killed by the server's out-of-memory killer, not by its own limit (peak memory observed: 6486 MiB; reserved: 6144 MiB); rerun it as is\n"),
            ),
            ("job_limit", String::new()),
        ] {
            let terminal = killed
                .clone()
                .with_oom_kill(cortexkit_exec_remote_types::OomKill::new(cause));
            let mut err = Vec::new();
            assert_eq!(settle(&terminal, &mut err), 137);
            assert_eq!(String::from_utf8(err).unwrap(), line, "{cause}");
        }
    }

    #[test]
    fn an_expired_wait_names_the_longer_wait_only_for_a_run() {
        let id = Uuid::now_v7();
        let reason = RefusalReason::from("queue_wait_exceeded".to_owned());
        let refused = TerminalRecord::new(id, Outcome::RefusedBeforeStart { reason }, 0, 0, 0);
        for (name, hint) in [
            ("run", "; a longer --queue-wait keeps its place in the line"),
            ("attach", ""),
        ] {
            let mut err = Vec::new();
            assert_eq!(settle_named(&refused, name, false, &mut err), EXIT_REFUSED);
            assert_eq!(
                String::from_utf8(err).unwrap(),
                format!("ck motor {name}: refused before start: queue_wait_exceeded{hint} (job_id={id})\n")
            );
        }
    }

    #[test]
    fn a_refusal_line_names_its_retry_hint_only_when_it_has_one() {
        let id = Uuid::now_v7();
        let refused = TerminalRecord::new(
            id,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerAuthenticationFailed,
            },
            0,
            0,
            0,
        );
        for (terminal, line) in [
            (
                refused
                    .clone()
                    .with_refusal_detail("runner_sign_unavailable")
                    .with_retry_after_ms(1500),
                format!("ck motor run: refused before start: runner_authentication_failed: runner_sign_unavailable (retry after 1500 ms) (job_id={id})\n"),
            ),
            (
                refused.clone().with_refusal_detail(
                    crate::hosted::Error::AccountAuthRequired.detail(),
                ),
                format!("ck motor run: refused before start: builds need a CortexKit account. Sign in with `ck account login`, then start the job again (hosted_account_auth_required, job_id={id})\n"),
            ),
            (
                refused.clone().with_refusal_detail(crate::hosted::Error::AccountNotFound.detail()),
                format!("ck motor run: refused before start: Remote Builds doesn't have permission to use your CortexKit account. Check the Remote Builds installation. (hosted_account_not_found, job_id={id})\n"),
            ),
            (
                refused.with_refusal_detail("runner_sign_grant_refused"),
                format!("ck motor run: refused before start: runner_authentication_failed: runner_sign_grant_refused (job_id={id})\n"),
            ),
        ] {
            let mut err = Vec::new();
            assert_eq!(settle(&terminal, &mut err), EXIT_REFUSED);
            assert_eq!(String::from_utf8(err).unwrap(), line);
        }
    }

    #[test]
    fn the_workspace_is_the_checkout_containing_cwd() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-workspace");
        let main = canonicalize(scratch.path()).unwrap().join("main");
        let nested = main.join("crates").join("x");
        fs::create_dir_all(&nested).unwrap();
        crate::snapshot::git(&main, &["init", "--quiet"]).unwrap();
        let args = RunArgs {
            cwd: Some(nested.clone()),
            timeout: 60,
            command: words("echo hi"),
            ..RunArgs::default()
        };
        let request = build_request(&args).unwrap();
        assert_eq!(request.workspace_key, main.to_str().unwrap());
        assert_eq!(request.repository_root, main.to_str().unwrap());
        assert_eq!(request.cwd, nested.to_str().unwrap());
        assert_eq!(request.command, "echo hi");
        assert_eq!(request.timeout, Some(60));
        assert!(request.env.is_empty(), "nothing is inherited");
        // A linked worktree is its own workspace, and its repository root is
        // the main checkout: ck-motor refuses a run whose repository root is
        // not the checkout that owns the workspace's git common directory.
        let git = |args: &[&str]| crate::snapshot::git(&main, args).unwrap();
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "initial",
        ]);
        let linked = main.parent().unwrap().join("linked");
        git(&[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "task",
            linked.to_str().unwrap(),
        ]);
        let request = build_request(&RunArgs {
            cwd: Some(linked.clone()),
            ..RunArgs::default()
        })
        .unwrap();
        assert_eq!(request.workspace_key, linked.to_str().unwrap());
        assert_eq!(request.repository_root, main.to_str().unwrap());
        let outside = RunArgs {
            cwd: Some(canonicalize(scratch.path()).unwrap()),
            ..args
        };
        // The scratch root itself may sit inside some checkout on a developer
        // machine; only assert that the result is not the nested repository.
        if let Ok(request) = build_request(&outside) {
            assert_ne!(request.workspace_key, main.to_str().unwrap());
        }
    }

    #[test]
    fn separate_git_directory_uses_the_checkout_when_invoked_directly() {
        let (_scratch, main, _) = separate_git_checkout();
        let request = build_request(&RunArgs {
            cwd: Some(main.clone()),
            ..RunArgs::default()
        })
        .unwrap();
        assert_eq!(request.workspace_key, main.to_str().unwrap());
        assert_eq!(request.repository_root, main.to_str().unwrap());
        crate::snapshot::validate(
            &request.workspace_key,
            &request.repository_root,
            &request.cwd,
        )
        .unwrap();
    }

    // Windows takes a space off the end of a folder's name.
    #[cfg(unix)]
    #[test]
    fn a_checkout_whose_name_ends_in_a_space_is_found() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-spaces");
        for name in ["pro ject", "project "] {
            let main = canonicalize(scratch.path()).unwrap().join(name);
            fs::create_dir(&main).unwrap();
            crate::snapshot::git(&main, &["init", "--quiet"]).unwrap();
            let request = build_request(&RunArgs {
                cwd: Some(main.clone()),
                ..RunArgs::default()
            })
            .unwrap();
            assert_eq!(request.workspace_key, main.to_str().unwrap());
            assert_eq!(request.repository_root, main.to_str().unwrap());
            crate::snapshot::validate(
                &request.workspace_key,
                &request.repository_root,
                &request.cwd,
            )
            .unwrap();
        }
    }

    #[test]
    fn linked_worktree_with_separate_git_directory_reports_an_unidentifiable_main_checkout() {
        let (scratch, main, metadata) = separate_git_checkout();
        let linked = scratch.join("linked");
        crate::snapshot::git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                linked.to_str().unwrap(),
            ],
        )
        .unwrap();
        let error = build_request(&RunArgs {
            cwd: Some(linked),
            ..RunArgs::default()
        })
        .expect_err("a linked worktree without a resolvable main checkout must be refused");
        assert!(
            error.contains("linked worktree") && error.contains("separate Git directory"),
            "{error}"
        );
        assert!(error.contains(metadata.to_str().unwrap()), "{error}");
    }

    fn separate_git_checkout() -> (cortexkit_test_support::ScratchDir, PathBuf, PathBuf) {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-separate-git-dir");
        let root = canonicalize(scratch.path()).unwrap();
        let main = root.join("main");
        let metadata = root.join("metadata").join("repo.git");
        fs::create_dir(metadata.parent().unwrap()).unwrap();
        crate::snapshot::git(
            &root,
            &[
                "init",
                "--quiet",
                "--separate-git-dir",
                metadata.to_str().unwrap(),
                main.to_str().unwrap(),
            ],
        )
        .unwrap();
        crate::snapshot::git(
            &main,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        (scratch, main, metadata)
    }
}

#[cfg(test)]
mod hosted_cli_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn queue_status(state: &str, waiting_on: &str) -> JobStatusReply {
        JobStatusReply {
            job_id: Uuid::now_v7(),
            state: state.into(),
            waiting_on: Some(waiting_on.into()),
            blocker: None,
            terminal: None,
            unit: None,
            unit_alive: None,
            queue_wait_ms: None,
        }
    }

    #[test]
    fn reconnecting_status_is_its_own_line_and_never_a_queue_line() {
        let reconnecting = crate::hosted::RECONNECTING_LABEL;
        let mut display = QueueDisplay::default();
        let mut err = Vec::new();
        display.observe(&queue_status("queued", reconnecting), &mut err);
        display.observe(&queue_status("queued", reconnecting), &mut err);
        display.observe(&queue_status("queued", "checkout disk"), &mut err);
        display.observe(&queue_status("queued", reconnecting), &mut err);
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "ck motor run: reconnecting to the server\n\
             ck motor run: queued: waiting for checkout disk\n\
             ck motor run: reconnecting to the server\n"
        );

        // A running job prints only that it started, never the lost link.
        let mut display = QueueDisplay::default();
        let mut err = Vec::new();
        display.observe(&queue_status("running", reconnecting), &mut err);
        display.observe(&queue_status("running", reconnecting), &mut err);
        assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    }

    // The refusal names the checkout, which on macOS can start with /private/var.
    const CANCEL_SECRET: &str = "fixture-cancel-secret-7d48";

    struct CheckoutCancelClient {
        workspace: Option<PathBuf>,
        checkout: Option<PathBuf>,
        force_setting: Result<Option<serde_json::Value>, &'static str>,
        cancels: AtomicUsize,
    }

    #[async_trait]
    impl ExecClient for CheckoutCancelClient {
        fn local_workspace(&self) -> Option<&Path> {
            self.workspace.as_deref()
        }
        async fn run(&self, _: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
            unreachable!()
        }
        async fn attach(&self, _: Uuid, _: &str) -> Result<Box<dyn RecordStream>, SubmitError> {
            unreachable!()
        }
        async fn status(&self, job_id: Uuid, secret: &str) -> Result<JobStatusReply, SubmitError> {
            assert_eq!(secret, CANCEL_SECRET);
            Ok(JobStatusReply {
                job_id,
                state: "running".into(),
                waiting_on: None,
                blocker: None,
                terminal: None,
                unit: None,
                unit_alive: None,
                queue_wait_ms: None,
            })
        }
        async fn status_json(
            &self,
            job_id: Uuid,
            secret: &str,
        ) -> Result<serde_json::Value, SubmitError> {
            let mut value = serde_json::to_value(self.status(job_id, secret).await?).unwrap();
            if let Some(checkout) = &self.checkout {
                value["checkout"] = json!(checkout);
            }
            let force_setting = self
                .force_setting
                .as_ref()
                .map_err(|message| SubmitError::Unknown((*message).into()))?;
            if let Some(force_setting) = force_setting {
                value[crate::module::CANCEL_CHECKOUT_FORCE_FIELD] = force_setting.clone();
            }
            Ok(value)
        }
        async fn cancel(&self, _: Uuid, secret: Option<&str>) -> Result<(), String> {
            assert_eq!(secret, Some(CANCEL_SECRET));
            self.cancels.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn cancel_checkouts() -> (cortexkit_test_support::ScratchDir, PathBuf, PathBuf) {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-cli-cancel-checkout");
        let root = canonicalize(scratch.path()).unwrap();
        let main = root.join("main");
        fs::create_dir(&main).unwrap();
        let git = |args: &[&str]| crate::snapshot::git(&main, args).unwrap();
        git(&["init", "--quiet"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "initial",
        ]);
        let linked = root.join("linked");
        git(&[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "task",
            linked.to_str().unwrap(),
        ]);
        (scratch, main, linked)
    }

    #[tokio::test]
    async fn cancel_from_a_different_checkout_is_refused_without_sending_cancel() {
        let (_scratch, main, linked) = cancel_checkouts();
        let client = CheckoutCancelClient {
            workspace: Some(workspace_root(Some(&linked)).unwrap()),
            checkout: Some(main.clone()),
            force_setting: Ok(None),
            cancels: AtomicUsize::new(0),
        };
        let args = parse_cancel_args(&[Uuid::now_v7().to_string()])
            .unwrap()
            .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = drive_cancel(&client, &args, CANCEL_SECRET, None, &mut out, &mut err).await;
        assert_eq!(code, EXIT_USAGE, "different checkout must be refused");
        assert_eq!(client.cancels.load(Ordering::SeqCst), 0);
        assert!(out.is_empty());
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains(main.to_str().unwrap()), "{err}");
        assert!(err.contains("--force"), "{err}");
        assert!(!err.contains(CANCEL_SECRET), "{err}");
    }

    #[tokio::test]
    async fn cancel_honors_the_live_checkout_guard_and_fails_closed() {
        let (_scratch, main, linked) = cancel_checkouts();
        let args = parse_cancel_args(&[Uuid::now_v7().to_string()])
            .unwrap()
            .unwrap();
        for (force_setting, expected) in [
            (Ok(Some(json!(false))), 0),
            (Ok(Some(json!(true))), EXIT_USAGE),
            (Ok(None), EXIT_USAGE),
            (Ok(Some(json!("false"))), EXIT_USAGE),
            (Err("status unavailable"), EXIT_USAGE),
        ] {
            let client = CheckoutCancelClient {
                workspace: Some(linked.clone()),
                checkout: Some(main.clone()),
                force_setting,
                cancels: AtomicUsize::new(0),
            };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(
                drive_cancel(&client, &args, CANCEL_SECRET, None, &mut out, &mut err).await,
                expected,
                "status field {:?}",
                client.force_setting,
            );
            if expected == 0 {
                assert_eq!(client.cancels.load(Ordering::SeqCst), 1);
                assert_eq!(out, b"cancelled\n");
                assert!(err.is_empty());
            } else {
                assert_eq!(client.cancels.load(Ordering::SeqCst), 0);
                assert!(out.is_empty());
                assert!(String::from_utf8_lossy(&err).contains("--force"));
            }
        }
    }

    #[tokio::test]
    async fn cancel_from_the_submitting_checkout_goes_through() {
        let (_scratch, main, _linked) = cancel_checkouts();
        let nested = main.join("nested");
        fs::create_dir(&nested).unwrap();
        let client = CheckoutCancelClient {
            workspace: Some(workspace_root(Some(&nested)).unwrap()),
            checkout: Some(main),
            force_setting: Ok(None),
            cancels: AtomicUsize::new(0),
        };
        let args = parse_cancel_args(&[Uuid::now_v7().to_string()])
            .unwrap()
            .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            drive_cancel(&client, &args, CANCEL_SECRET, None, &mut out, &mut err).await,
            0
        );
        assert_eq!(client.cancels.load(Ordering::SeqCst), 1);
        assert_eq!(out, b"cancelled\n");
        assert!(err.is_empty());
    }

    #[tokio::test]
    async fn force_cancel_skips_checkout_affinity() {
        let (_scratch, main, linked) = cancel_checkouts();
        for (workspace, checkout) in [(Some(linked), Some(main)), (None, None)] {
            let client = CheckoutCancelClient {
                workspace,
                checkout,
                force_setting: Ok(None),
                cancels: AtomicUsize::new(0),
            };
            let args = parse_cancel_args(&["--force".into(), Uuid::now_v7().to_string()])
                .unwrap()
                .unwrap();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(
                drive_cancel(&client, &args, CANCEL_SECRET, None, &mut out, &mut err).await,
                0
            );
            assert_eq!(client.cancels.load(Ordering::SeqCst), 1);
            assert_eq!(out, b"cancelled\n");
            assert!(err.is_empty());
        }
    }

    #[tokio::test]
    async fn cancel_with_an_unknown_checkout_or_outside_a_checkout_is_refused() {
        let (_scratch, main, _linked) = cancel_checkouts();
        for (workspace, checkout) in [
            (Some(main.clone()), None),
            (None, Some(main.clone())),
            (None, None),
        ] {
            let client = CheckoutCancelClient {
                workspace,
                checkout: checkout.clone(),
                force_setting: Ok(None),
                cancels: AtomicUsize::new(0),
            };
            let args = parse_cancel_args(&[Uuid::now_v7().to_string()])
                .unwrap()
                .unwrap();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(
                drive_cancel(&client, &args, CANCEL_SECRET, None, &mut out, &mut err).await,
                EXIT_USAGE
            );
            assert_eq!(client.cancels.load(Ordering::SeqCst), 0);
            assert!(out.is_empty());
            let err = String::from_utf8(err).unwrap();
            assert!(err.contains("--force"), "{err}");
            if let Some(checkout) = checkout {
                assert!(err.contains(checkout.to_str().unwrap()), "{err}");
            } else {
                assert!(err.contains("checkout: unknown"), "{err}");
            }
        }
    }

    #[tokio::test]
    async fn status_prints_the_checkout_line_and_preserves_json() {
        let (_scratch, main, _linked) = cancel_checkouts();
        for checkout in [Some(main), None] {
            let client = CheckoutCancelClient {
                workspace: None,
                checkout: checkout.clone(),
                force_setting: Ok(None),
                cancels: AtomicUsize::new(0),
            };
            let args = AttachArgs {
                job_id: Uuid::now_v7(),
                secret_file: None,
                status: true,
            };
            let (_, mut interrupts) = mpsc::channel(1);
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(
                drive_attach(
                    &client,
                    &args,
                    CANCEL_SECRET,
                    &mut out,
                    &mut err,
                    &mut interrupts
                )
                .await,
                0
            );
            let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(value["state"], "running");
            assert_eq!(value["checkout"], json!(checkout));
            let expected = checkout
                .as_deref()
                .and_then(Path::to_str)
                .unwrap_or("unknown");
            assert_eq!(
                String::from_utf8(err).unwrap(),
                format!("checkout: {expected}\n")
            );
            assert_eq!(client.cancels.load(Ordering::SeqCst), 0);
        }
    }

    struct Records(VecDeque<Vec<u8>>);
    #[async_trait]
    impl RecordStream for Records {
        async fn next(&mut self) -> Result<Option<Vec<u8>>, StreamFailure> {
            Ok(self.0.pop_front())
        }
    }
    struct UnusedClient;
    #[async_trait]
    impl ExecClient for UnusedClient {
        async fn run(&self, _: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
            unreachable!()
        }
        async fn attach(&self, _: Uuid, _: &str) -> Result<Box<dyn RecordStream>, SubmitError> {
            unreachable!()
        }
        async fn status(&self, _: Uuid, _: &str) -> Result<JobStatusReply, SubmitError> {
            unreachable!()
        }
        async fn cancel(&self, _: Uuid, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
    }

    struct DirectRunClient(Vec<Vec<u8>>);
    #[async_trait]
    impl ExecClient for DirectRunClient {
        async fn run(&self, _: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
            Ok(Box::new(Records(VecDeque::from(self.0.clone()))))
        }
        async fn attach(&self, _: Uuid, _: &str) -> Result<Box<dyn RecordStream>, SubmitError> {
            unreachable!()
        }
        async fn status(&self, _: Uuid, _: &str) -> Result<JobStatusReply, SubmitError> {
            unreachable!()
        }
        async fn cancel(&self, _: Uuid, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
    }

    struct SecretCheckingClient {
        expected_secret: String,
    }
    #[async_trait]
    impl ExecClient for SecretCheckingClient {
        async fn run(&self, _: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
            unreachable!()
        }
        async fn attach(
            &self,
            job_id: Uuid,
            secret: &str,
        ) -> Result<Box<dyn RecordStream>, SubmitError> {
            assert_eq!(secret, self.expected_secret);
            let terminal = TerminalRecord::new(job_id, Outcome::Exit { code: 0 }, 0, 0, 0);
            Ok(Box::new(Records(VecDeque::from([serde_json::to_vec(
                &StreamRecord::Terminal(terminal),
            )
            .unwrap()]))))
        }
        async fn status(&self, job_id: Uuid, secret: &str) -> Result<JobStatusReply, SubmitError> {
            assert_eq!(secret, self.expected_secret);
            let mut terminal = TerminalRecord::new(job_id, Outcome::Exit { code: 0 }, 0, 0, 0)
                .with_ran(motor_protocol::Ran::Remote);
            terminal.queue_wait_ms = 17;
            Ok(JobStatusReply {
                blocker: None,
                job_id,
                state: "terminal".into(),
                waiting_on: None,
                terminal: Some(terminal),
                unit: None,
                unit_alive: None,
                queue_wait_ms: Some(17),
            })
        }
        async fn status_json(
            &self,
            job_id: Uuid,
            secret: &str,
        ) -> Result<serde_json::Value, SubmitError> {
            let mut value = serde_json::to_value(self.status(job_id, secret).await?).unwrap();
            value["placement"] = "first_party/test-host".into();
            value["placement_wait_ms"] = 81.into();
            value["runner_queue_wait_ms"] = 17.into();
            Ok(value)
        }
        async fn cancel(&self, _: Uuid, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn accepted_hosted_placement_uses_provider_and_preserves_first_party_output() {
        for (placement, workspace_slot, hide_names, expected) in [
            (
                Some(("boat:allocation", Some("bx_63zeabdp"))),
                None,
                false,
                "boat/bx_63zeabdp",
            ),
            (
                Some(("test-host", None)),
                None,
                false,
                "first_party/test-host",
            ),
            (
                Some(("ovh-1", None)),
                Some(2),
                false,
                "first_party/ovh-1, checkout copy 2",
            ),
            (None, None, false, "first_party/unknown"),
            (
                Some(("private-host", Some("private-vm"))),
                None,
                true,
                "first_party",
            ),
        ] {
            let id = Uuid::now_v7();
            let mut accepted = motor_protocol::Accepted::new(id, 0);
            if hide_names {
                accepted = accepted
                    .with_placement(cortexkit_exec_remote_types::Placement::new("first_party"));
            }
            let mut record = serde_json::to_value(StreamRecord::Accepted(accepted)).unwrap();
            let state = crate::HostedJobState {
                placement: placement.map(|(host, vm)| motor_lease::Placement {
                    host: host.into(),
                    vm: vm.map(str::to_owned),
                }),
                workspace_slot,
                max_runtime_s: Some(60),
                ..crate::HostedJobState::default()
            };
            record["hosted"] = crate::module::direct_hosted_value(&state, hide_names).unwrap();
            let terminal =
                StreamRecord::Terminal(TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0));
            let records = Records(VecDeque::from([
                serde_json::to_vec(&record).unwrap(),
                serde_json::to_vec(&terminal).unwrap(),
            ]));
            let (_, mut interrupts) = mpsc::channel(1);
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = consume(
                &UnusedClient,
                Box::new(records),
                Session {
                    files_copied: None,
                    records: None,
                    returns: returned_files::Returns::new(
                        None,
                        None,
                        cortexkit_exec_remote_types::RETURN_CHUNKED_MAX_BYTES_CAP,
                    ),
                    job_id: None,
                    secret: None,
                    secret_file: None,
                    secret_for_attach: None,
                    default_secret_directory: None,
                    default_secret_file: None,
                    initial_recovery: None,
                    cancel: false,
                    attach_secret_path: None,
                },
                &mut out,
                &mut err,
                &mut interrupts,
            )
            .await;
            assert_eq!(code, 0);
            let err = String::from_utf8(err).unwrap();
            assert!(
                err.lines().any(|line| line
                    == format!("ck motor run: placement: {expected}, max runtime: 60 s")),
                "{err}"
            );
        }
    }

    #[test]
    fn the_last_line_shows_the_highest_memory_use_when_it_is_known() {
        let terminal = || TerminalRecord::new(Uuid::now_v7(), Outcome::Exit { code: 0 }, 0, 0, 0);
        assert_eq!(memory_use(&terminal()), "");
        let used = || terminal().with_memory_peak_working_mib(4300);
        assert_eq!(memory_use(&used()), ", peak memory observed: 4.2 GiB");
        assert_eq!(
            memory_use(&used().with_memory_stated_mib(16384)),
            ", peak memory observed: 4.2 GiB; reserved: 16 GiB"
        );
    }

    #[tokio::test]
    async fn hosted_cli_completion_prints_billing_and_keeps_real_exit_code() {
        for (billed, billing, expected) in [
            (
                Some(6001),
                crate::BillingStatus::Available,
                "billed: 6.001 vCPU-s",
            ),
            (None, crate::BillingStatus::Pending, "billed: pending"),
            (
                None,
                crate::BillingStatus::Unavailable,
                "billed: unavailable",
            ),
        ] {
            let id = Uuid::now_v7();
            let terminal = TerminalRecord::new(id, Outcome::Exit { code: 23 }, 0, 0, 0)
                .with_memory_peak_working_mib(17962)
                .with_memory_stated_mib(16384);
            let mut record = serde_json::to_value(StreamRecord::Terminal(terminal)).unwrap();
            record["hosted"] = serde_json::to_value(crate::HostedJobState {
                billed_vcpu_ms: billed,
                billing,
                ..crate::HostedJobState::default()
            })
            .unwrap();
            let records = Records(VecDeque::from([serde_json::to_vec(&record).unwrap()]));
            let (_, mut interrupts) = mpsc::channel(1);
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = consume(
                &UnusedClient,
                Box::new(records),
                Session {
                    files_copied: None,
                    records: None,
                    returns: returned_files::Returns::new(
                        None,
                        None,
                        cortexkit_exec_remote_types::RETURN_CHUNKED_MAX_BYTES_CAP,
                    ),
                    job_id: Some(id),
                    secret: None,
                    secret_file: None,
                    secret_for_attach: None,
                    default_secret_directory: None,
                    default_secret_file: None,
                    initial_recovery: None,
                    cancel: false,
                    attach_secret_path: None,
                },
                &mut out,
                &mut err,
                &mut interrupts,
            )
            .await;
            assert_eq!(code, 23);
            let err = String::from_utf8(err).unwrap();
            assert!(
                err.contains(&format!(
                    "{expected}, peak memory observed: 17.5 GiB; reserved: 16 GiB"
                )),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn record_file_captures_protocol_without_cli_diagnostics_or_credentials() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-cli-record-file");
        let directory = prepare_default_secret_directory_under(scratch.path()).unwrap();
        let path = scratch.join("records.jsonl");
        let id = Uuid::now_v7();
        let mut accepted =
            json!({"type":"accepted", "job_id":id, "queue_position":0, "platform":"macos"});
        accepted["direct_job"] = json!({"job_id":id,"secret":"private-reattach-token"});
        let records = [
            accepted,
            json!(StreamRecord::Started(motor_protocol::Started::new(0, 0, 1))),
            json!(StreamRecord::Output(motor_protocol::Output::new(
                1,
                OutputStream::Stdout,
                motor_protocol::BytePayload(vec![0, 255, 10])
            ))),
            json!(StreamRecord::Output(motor_protocol::Output::new(
                2,
                OutputStream::Stderr,
                motor_protocol::BytePayload(b"guest error\n".to_vec())
            ))),
            json!(StreamRecord::Terminal(TerminalRecord::new(
                id,
                Outcome::Exit { code: 23 },
                1,
                0,
                0
            ))),
        ];
        let client = DirectRunClient(
            records
                .iter()
                .map(|r| serde_json::to_vec(r).unwrap())
                .collect(),
        );
        let request = RunRequest::new("workspace", "repository", "workspace", "false");
        let (_, mut interrupts) = mpsc::channel(1);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = drive_run_with_secret_directory(
            &client,
            &request,
            (None, Some(records::Capture::create(&path).unwrap())),
            Some(directory),
            &mut out,
            &mut err,
            &mut interrupts,
        )
        .await;
        assert_eq!(code, 23);
        assert_eq!(out, vec![0, 255, 10]);
        assert!(String::from_utf8_lossy(&err).contains("secret-file="));
        let capture = std::fs::read_to_string(path).unwrap();
        assert!(!capture.contains("private-reattach-token") && !capture.contains("secret-file="));
        let saved: Vec<serde_json::Value> = capture
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(saved.len(), 5);
        assert_eq!(saved[0]["platform"], "macos");
        assert_eq!(saved[1]["type"], "started");
        assert_eq!(saved[2]["bytes"], "AP8K");
        assert_eq!(saved[3]["bytes"], "Z3Vlc3QgZXJyb3IK");
        assert_eq!(saved[4]["outcome"], json!({"type":"exit", "code":23}));
    }

    #[tokio::test]
    async fn default_run_secret_never_reaches_output_and_attach_finds_it_by_id() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-cli-default-secret");
        let directory = prepare_default_secret_directory_under(scratch.path()).unwrap();
        let job_id = Uuid::now_v7();
        let secret = "c".repeat(64);
        let terminal = TerminalRecord::new(job_id, Outcome::Exit { code: 0 }, 0, 0, 0);
        let mut record = serde_json::to_value(StreamRecord::Terminal(terminal)).unwrap();
        record["direct_job"] = json!({ "job_id": job_id, "secret": secret });
        let client = DirectRunClient(vec![serde_json::to_vec(&record).unwrap()]);
        let request = RunRequest::new("workspace", "repository", "workspace", "true");
        let (_, mut interrupts) = mpsc::channel(1);
        let mut out = Vec::new();
        let mut err = Vec::new();

        let code = drive_run_with_secret_directory(
            &client,
            &request,
            (None, None),
            Some(directory.clone()),
            &mut out,
            &mut err,
            &mut interrupts,
        )
        .await;
        assert_eq!(code, 0);
        assert!(!out
            .windows(secret.len())
            .any(|window| window == secret.as_bytes()));
        assert!(!err
            .windows(secret.len())
            .any(|window| window == secret.as_bytes()));
        assert!(String::from_utf8(err)
            .unwrap()
            .contains(&format!("job_id={job_id} secret-file=")));
        assert_eq!(
            fs::read_to_string(default_secret_path(&directory, job_id))
                .unwrap()
                .trim(),
            secret
        );

        let attach_id = Uuid::now_v7();
        let attach_secret = "e".repeat(64);
        let mut secret_file = SecretFile::create_default(&directory, attach_id).unwrap();
        secret_file.save(&attach_secret).unwrap();
        let args = AttachArgs {
            job_id: attach_id,
            secret_file: None,
            status: false,
        };
        let found = reattach_secret(attach_id, None, &b""[..], |id| {
            SecretFile::open_default(&directory, id)
        });
        assert_eq!(found.secret, attach_secret);
        assert_eq!(
            found.default_file,
            Some(default_secret_path(&directory, attach_id))
        );
        let client = SecretCheckingClient {
            expected_secret: attach_secret,
        };
        let (_, mut interrupts) = mpsc::channel(1);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = drive_attach_inner(
            &client,
            &args,
            found,
            reattach::Wait::new(),
            &mut out,
            &mut err,
            &mut interrupts,
        )
        .await;
        assert_eq!(code, 0);
        assert!(default_secret_path(&directory, attach_id).exists());
    }

    #[test]
    fn terminal_secret_retention_starts_at_completion_and_is_swept_after_24_hours() {
        let scratch = cortexkit_test_support::ScratchDir::new("terminal-secret-retention");
        let directory = prepare_default_secret_directory_under(scratch.path()).unwrap();
        let id = Uuid::now_v7();
        let mut file = SecretFile::create_default(&directory, id).unwrap();
        file.save(&"a".repeat(64)).unwrap();
        let old = SystemTime::now() - JOB_SECRET_RETENTION - Duration::from_secs(60);
        file.file
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
        retain_terminal_secret(&file.path).unwrap();
        sweep_default_secrets(&directory).unwrap();
        assert!(SecretFile::open_default(&directory, id).is_some());
        file.file
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
        sweep_default_secrets(&directory).unwrap();
        assert!(SecretFile::open_default(&directory, id).is_none());
    }

    #[tokio::test]
    async fn finished_status_keeps_credentials_and_additive_placement_timing_fields() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-cli-finished-status");
        let directory = prepare_default_secret_directory_under(scratch.path()).unwrap();
        let id = Uuid::now_v7();
        let secret = "a".repeat(64);
        let mut file = SecretFile::create_default(&directory, id).unwrap();
        file.save(&secret).unwrap();
        let client = SecretCheckingClient {
            expected_secret: secret.clone(),
        };
        for _ in 0..2 {
            let found = reattach_secret(id, None, &b""[..], |id| {
                SecretFile::open_default(&directory, id)
            });
            let (_, mut interrupts) = mpsc::channel(1);
            let mut out = Vec::new();
            let mut err = Vec::new();
            assert_eq!(
                drive_attach_inner(
                    &client,
                    &AttachArgs {
                        job_id: id,
                        secret_file: None,
                        status: true
                    },
                    found,
                    reattach::Wait::new(),
                    &mut out,
                    &mut err,
                    &mut interrupts
                )
                .await,
                0
            );
            let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(
                value["terminal"]["outcome"],
                json!({"type": "exit", "code": 0})
            );
            assert_eq!(value["terminal"]["ran"], "remote");
            assert_eq!(value["placement"], "first_party/test-host");
            assert_eq!(value["placement_wait_ms"], 81);
            assert_eq!(value["runner_queue_wait_ms"], 17);
            assert!(SecretFile::open_default(&directory, id).is_some());
            assert!(!String::from_utf8(out).unwrap().contains(&secret));
            assert!(!String::from_utf8(err).unwrap().contains(&secret));
        }
    }

    #[tokio::test]
    async fn cancel_of_a_finished_job_keeps_its_default_secret() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-cli-cancel-finished");
        let directory = prepare_default_secret_directory_under(scratch.path()).unwrap();
        let id = Uuid::now_v7();
        let secret = "b".repeat(64);
        let mut file = SecretFile::create_default(&directory, id).unwrap();
        file.save(&secret).unwrap();
        let client = SecretCheckingClient {
            expected_secret: secret.clone(),
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            cancel_line(&client, id, &secret, Some(file), &mut out, &mut err).await,
            0
        );
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("already finished:"));
        assert!(SecretFile::open_default(&directory, id).is_some());
    }

    #[tokio::test]
    async fn default_secret_save_collision_refuses_without_printing_the_secret() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-cli-secret-collision");
        let directory = prepare_default_secret_directory_under(scratch.path()).unwrap();
        let job_id = Uuid::now_v7();
        let secret = "f".repeat(64);
        let target = scratch.join("target");
        std::fs::write(&target, "do not replace").unwrap();
        crate::local_files::test_support::link(&target, &default_secret_path(&directory, job_id));
        let terminal = TerminalRecord::new(job_id, Outcome::Exit { code: 0 }, 0, 0, 0);
        let mut record = serde_json::to_value(StreamRecord::Terminal(terminal)).unwrap();
        record["direct_job"] = json!({ "job_id": job_id, "secret": secret });
        let client = DirectRunClient(vec![serde_json::to_vec(&record).unwrap()]);
        let request = RunRequest::new("workspace", "repository", "workspace", "true");
        let (_, mut interrupts) = mpsc::channel(1);
        let mut out = Vec::new();
        let mut err = Vec::new();

        let code = drive_run_with_secret_directory(
            &client,
            &request,
            (None, None),
            Some(directory),
            &mut out,
            &mut err,
            &mut interrupts,
        )
        .await;
        assert_eq!(code, EXIT_UNKNOWN);
        assert!(!out
            .windows(secret.len())
            .any(|window| window == secret.as_bytes()));
        assert!(!err
            .windows(secret.len())
            .any(|window| window == secret.as_bytes()));
        assert_eq!(
            String::from_utf8(err).unwrap(),
            format!("ck motor run: could not save the reattach secret for job_id={job_id}\n")
        );
        assert_eq!(std::fs::read_to_string(target).unwrap(), "do not replace");
    }
}

/// Export the complete durable store before placing a journal-unaware binary.
pub fn store_checkpoint_main(args: &[String]) -> u8 {
    let command = Command::StoreCheckpoint;
    if has_help(args, command) {
        return command.report(&command.help());
    }
    let [flag, rest @ ..] = args else {
        return command.usage_error("--root needs a store directory");
    };
    match command.option(flag).map(|spec| spec.key) {
        Some(OptionKey::Root) => (),
        _ if flag.starts_with('-') => return command.usage_error(unknown_option(flag)),
        _ => return command.usage_error("expected --root STORE_DIR"),
    }
    let root = match rest {
        [root] if !root.is_empty() => root,
        _ => return command.usage_error(unexpected_args(rest, "--root needs one store directory")),
    };
    match crate::storage::Storage::open_for_checkpoint(Path::new(root))
        .and_then(|store| store.shutdown())
    {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("ck-motor store-checkpoint: {error}; do not roll back until export succeeds");
            1
        }
    }
}
