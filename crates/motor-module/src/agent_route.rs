//! What the `exec-remote/v1` agent route adds to a job's stream: the hosted
//! placement and billing on its terminal record, and the files its caller
//! asked to have returned.
//!
//! The direct route (`ck motor run`) attaches its own JSON fields instead; see
//! `pump_direct_secret` in `module.rs`.
use crate::{
    hosted::placement::{redact_names, FIRST_PARTY},
    local_files::to_git,
    module::forward,
    storage::Storage,
    HostedJobState, JobStream, ReturnOptions,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use cortexkit_exec_remote_types as shared;
use motor_protocol::{
    BytePayload, HostedUsage, JobStatusReply, Outcome, RefusalReason, RunRequest, StreamRecord,
    TerminalRecord, Uuid, RETURN_MAX_BYTES,
};
use std::{
    io,
    path::{Component, Path},
};
use subc_client_rs::RequestCtx;

/// Why an agent `exec.run` request's returned-file fields were refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReturnRequestError {
    /// Refused as `invalid_params` before any job exists; the message names
    /// the offending field.
    InvalidParams(String),
    /// Refused before start as `request_rejected` with this detail code, the
    /// same code the direct route uses for paths outside its lexical bounds.
    Rejected(&'static str),
}

/// Take the returned-file fields out of an agent request, so they never reach
/// storage, logs or the runner in their caller-facing form.
///
/// The caller names paths relative to `cwd`. The runner protocol, like the
/// direct route, takes absolute paths under the workspace, so each path is
/// joined to `cwd`. Lexical bounds (no `..`, at most 64 paths, inside the
/// workspace) are then checked by the same validation the direct route uses,
/// before any lease or upload.
///
/// An empty `return_paths` disables collection: the shared contract makes a
/// non-empty list the only opt-in to the `return_result` record, and older
/// callers cannot send the field at all. The byte cap is still checked, as the
/// contract requires an over-cap value to be refused whether or not paths
/// accompany it.
///
/// With `return_chunked`, the cap may be up to `RETURN_LARGE_MAX_BYTES_CAP`
/// and defaults to 10 MiB, and the runner answers with `return_chunk` records and
/// one `return_manifest` instead of a `return_result`.
///
/// Returns the runner-side options and what to store with the job, or `None`
/// when the caller asked for no files.
pub(crate) fn take_return_request(
    request: &mut RunRequest,
) -> Result<Option<ReturnRequest>, ReturnRequestError> {
    let paths = std::mem::take(&mut request.return_paths);
    let cap = request.return_max_bytes.take();
    let chunked = std::mem::take(&mut request.return_chunked);
    // Submission checks authorize the negotiated maximum; without chunking the 256 KiB cap of
    // a single return_result record stays.
    let limit = if chunked {
        shared::RETURN_LARGE_MAX_BYTES_CAP
    } else {
        shared::RETURN_MAX_BYTES_CAP
    };
    if let Some(cap) = cap.filter(|cap| *cap > limit) {
        return Err(ReturnRequestError::InvalidParams(format!(
            "return_max_bytes {cap} exceeds the {limit} byte cap"
        )));
    }
    if paths.is_empty() {
        return Ok(None);
    }
    let cwd = Path::new(&request.cwd);
    let mut absolute = Vec::with_capacity(paths.len());
    for path in &paths {
        // Joining a path from a root would replace `cwd` rather than extend it.
        // On Windows that is also one with only a root or only a drive.
        if matches!(
            Path::new(path).components().next(),
            Some(Component::RootDir | Component::Prefix(_))
        ) {
            return Err(ReturnRequestError::Rejected("return_paths_exceeded"));
        }
        // A path may climb out of `cwd` with `..` to reach another part of the
        // workspace. Resolve it here, so the runner gets a plain absolute path;
        // the submission check then refuses anything outside the workspace.
        let joined = lexically_normal(&cwd.join(path))
            .ok_or(ReturnRequestError::Rejected("return_paths_exceeded"))?;
        absolute.push(joined.to_string_lossy().into_owned());
    }
    Ok(Some(ReturnRequest {
        options: ReturnOptions {
            return_paths: absolute,
            return_max_bytes: cap.unwrap_or(if chunked {
                shared::RETURN_CHUNKED_MAX_BYTES_CAP
            } else {
                RETURN_MAX_BYTES
            }),
            return_chunked: chunked,
        },
        cwd: request.cwd.clone(),
        requested: Some(paths),
    }))
}

/// `path` with `.` and `..` resolved without touching the filesystem, or `None`
/// if `..` would climb above the root. Symlinks are not followed here; the
/// runner refuses linked path components when it collects the files.
pub(crate) fn lexically_normal(path: &Path) -> Option<std::path::PathBuf> {
    let mut normal = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normal.pop() || normal.as_os_str().is_empty() {
                    return None;
                }
            }
            other => normal.push(other),
        }
    }
    Some(normal)
}

/// `path` relative to `cwd`, climbing with `..` where `path` lies outside it.
/// Both are absolute and already normal, as the runner echoes the paths this
/// module resolved. The caller reads it with `/` on every system.
fn caller_relative(path: &Path, cwd: &Path) -> String {
    let path_parts: Vec<_> = path.components().collect();
    let cwd_parts: Vec<_> = cwd.components().collect();
    let shared = path_parts
        .iter()
        .zip(&cwd_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut relative = std::path::PathBuf::new();
    for _ in shared..cwd_parts.len() {
        relative.push("..");
    }
    for part in &path_parts[shared..] {
        relative.push(part);
    }
    to_git(&relative).to_string_lossy().into_owned()
}

/// The runner-side form of an agent's returned-file request, and what the
/// agent route needs to turn the runner's answer back into the caller's terms.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReturnRequest {
    pub options: ReturnOptions,
    /// The request's `cwd`, which turns runner paths back into caller paths.
    pub cwd: String,
    /// The paths exactly as the caller sent them, kept only for a chunked
    /// request: its `return_manifest` must echo each one unchanged, and
    /// joining to `cwd` and stripping it again can normalise a path (for
    /// example `./out` becomes `out`).
    pub requested: Option<Vec<String>>,
}

/// The hosted placement and billing to report on a job's terminal record.
///
/// Only a job whose Run frame was sent to a hosted runner ran hosted. A job
/// whose lease never reached that point, or a spill sent back to the build
/// server, reports nothing. Billing is reported once settled; while it is
/// pending, or if settlement failed, `billed_vcpu_ms` is absent. Nothing here
/// waits for billing. The job stream already holds a first-party hosted
/// terminal up to five seconds for the host's settlement record, and settles a
/// Boat job with the broker first. A later `exec.attach` or `exec.status`
/// reads whatever figure has settled by then.
fn hosted_usage(state: Option<&HostedJobState>, hide_names: bool) -> Option<HostedUsage> {
    let state = state.filter(|state| state.run_sent())?;
    let placement = state.placement.as_ref()?;
    let usage = HostedUsage::new(if hide_names {
        FIRST_PARTY
    } else {
        &placement.host
    });
    Some(
        match state
            .billed_vcpu_ms
            .filter(|_| state.billing == crate::BillingStatus::Available)
        {
            Some(billed) => usage.with_billed_vcpu_ms(billed),
            None => usage,
        },
    )
}

pub(crate) fn redact_terminal(terminal: &mut TerminalRecord, state: &HostedJobState) {
    if let Some(detail) = &mut terminal.refusal_detail {
        redact_names(detail, state);
    }
    if let Outcome::RefusedBeforeStart {
        reason: RefusalReason::Unknown(code),
    } = &mut terminal.outcome
    {
        redact_names(code, state);
    }
}

fn caller_terminal(
    mut terminal: TerminalRecord,
    state: Option<&HostedJobState>,
    hide_names: bool,
) -> TerminalRecord {
    if let Some(state) = state.filter(|_| hide_names) {
        redact_terminal(&mut terminal, state);
    }
    match hosted_usage(state, hide_names) {
        Some(usage) => terminal.with_hosted(usage),
        None => terminal,
    }
}

/// Add hosted placement and billing to an `exec.status` reply's terminal.
pub(crate) fn status_with_hosted(
    mut reply: JobStatusReply,
    state: Option<&HostedJobState>,
    hide_names: bool,
) -> JobStatusReply {
    if let Some(state) = state.filter(|_| hide_names) {
        for text in std::iter::once(&mut reply.state)
            .chain(reply.waiting_on.as_mut())
            .chain(reply.unit.as_mut())
        {
            redact_names(text, state);
        }
    }
    reply.terminal = reply
        .terminal
        .map(|terminal| caller_terminal(terminal, state, hide_names));
    reply
}

/// The caller-facing form of the runner's return result: cwd-relative paths
/// and decoded bytes. `None` only if stored file data is not valid base64,
/// which the runner never produces.
pub(crate) fn return_record(
    result: motor_protocol::ReturnResult,
    cwd: &str,
) -> Option<shared::ReturnResult> {
    if let Some(files) = result.returned_files {
        let mut returned = Vec::with_capacity(files.len());
        for file in files {
            let Ok(data) = STANDARD.decode(&file.data) else {
                tracing::warn!(job_id = %result.job_id, "stored return result has invalid file data; not forwarded");
                return None;
            };
            let path = caller_relative(Path::new(&file.path), Path::new(cwd));
            let mut returned_file = shared::ReturnedFile::new(path, file.sha256, BytePayload(data));
            if let Some(executable) = file.executable {
                returned_file = returned_file.with_executable(executable);
            }
            returned.push(returned_file);
        }
        return Some(shared::ReturnResult::with_files(
            result.job_id,
            result.seq,
            returned,
        ));
    }
    let failed = result.return_paths_failed?;
    // Both protocols spell causes in snake_case; the caller's set is open, so
    // a cause added to the runner later still reaches it as written.
    let cause = serde_json::to_value(failed.cause)
        .ok()
        .and_then(|cause| cause.as_str().map(str::to_owned))
        .unwrap_or_default();
    Some(shared::ReturnResult::failed(
        result.job_id,
        result.seq,
        shared::ReturnPathsFailed::new(
            failed.measured_bytes,
            failed.cap_bytes,
            shared::ReturnPathsFailureCause::from(cause),
        ),
    ))
}

/// The caller-facing form of the runner's manifest: each entry carries the
/// path exactly as the caller requested it. The runner lists the absolute
/// paths it was sent, in request order, so entries map by position, and an entry
/// beyond the request is left out. Only a job that an older ck-motor stored without
/// the list keeps the runner's paths.
pub(crate) fn caller_manifest(
    mut manifest: shared::ReturnManifest,
    requested: Option<&[String]>,
) -> shared::ReturnManifest {
    if let Some(requested) = requested {
        manifest.files.truncate(requested.len());
        for (entry, path) in manifest.files.iter_mut().zip(requested) {
            entry.path = path.clone();
        }
    }
    manifest
}

/// The records an agent caller receives for one record from the job stream.
/// Only the terminal record changes: it gains the hosted usage, and when the
/// caller asked for returned files the return result goes immediately before
/// it. `from_seq` is the caller's resume cursor, so a reattach does not repeat
/// a return result the caller already received.
pub(crate) fn agent_records(
    storage: &Storage,
    id: Uuid,
    from_seq: u64,
    record: StreamRecord,
) -> Vec<StreamRecord> {
    let terminal = match record {
        StreamRecord::Terminal(terminal) => terminal,
        StreamRecord::ReturnManifest(manifest) => {
            let requested = storage.job(id).and_then(|job| job.return_requested);
            return vec![StreamRecord::ReturnManifest(caller_manifest(
                manifest,
                requested.as_deref(),
            ))];
        }
        record => return vec![record],
    };
    let job = storage.job(id);
    let mut records = Vec::with_capacity(2);
    if let Some(job) = &job {
        if let (Some(result), Some(cwd)) = (&job.return_result, &job.return_cwd) {
            if result.seq >= from_seq {
                records.extend(return_record(result.clone(), cwd).map(StreamRecord::ReturnResult));
            }
        }
    }
    let mut terminal = terminal;
    crate::motor::cancel_any::explain(&mut terminal, job.as_ref());
    let state = job.as_ref().and_then(|job| job.hosted_route_ref());
    let hide_names = job.as_ref().is_some_and(|job| job.hides_hosted_names());
    records.push(StreamRecord::Terminal(caller_terminal(
        terminal, state, hide_names,
    )));
    records
}

/// Forward an agent job's stream to its caller until the terminal record.
pub(crate) async fn pump(ctx: &RequestCtx, stream: JobStream, from_seq: u64) -> io::Result<()> {
    pump_inner(ctx, stream, from_seq, None).await
}

pub(crate) async fn pump_after(
    ctx: &RequestCtx,
    stream: JobStream,
    cursor: Option<u64>,
) -> io::Result<()> {
    pump_inner(ctx, stream, 0, cursor).await
}

async fn pump_inner(
    ctx: &RequestCtx,
    stream: JobStream,
    from_seq: u64,
    cursor: Option<u64>,
) -> io::Result<()> {
    let id = stream.job_id;
    let storage = stream.storage();
    forward(ctx.cancelled(), stream, |record| {
        let records = agent_records(&storage, id, from_seq, record);
        async move {
            for record in records {
                if !crate::motor::submission_key::after_cursor(&record, cursor) {
                    continue;
                }
                crate::module::reply(ctx, &record).await?;
            }
            Ok(())
        }
    })
    .await
}

/// The records `pump` would send an agent caller for this stream, through its
/// terminal record, for tests that run a `Motor` without a module connection.
#[cfg(test)]
pub(crate) async fn agent_stream(mut stream: JobStream, from_seq: u64) -> Vec<StreamRecord> {
    let storage = stream.storage();
    let mut records = Vec::new();
    loop {
        let record =
            tokio::time::timeout(std::time::Duration::from_secs(30), stream.records.recv())
                .await
                .expect("timed out waiting for a job record")
                .expect("stream ended without a terminal record")
                .unwrap();
        let terminal = matches!(record, StreamRecord::Terminal(_));
        records.extend(agent_records(&storage, stream.job_id, from_seq, record));
        if terminal {
            return records;
        }
    }
}

#[cfg(test)]
#[path = "agent_route_tests.rs"]
mod tests;
