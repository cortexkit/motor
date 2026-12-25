//! `ck motor cancel JOB_ID --any`: ends a build of this computer that
//! something else started, without its secret and from any folder.

use super::{
    build_text,
    commands::{has_help, unexpected_args},
    describe_outcome, operator, Command, EXIT_REFUSED, EXIT_USAGE,
};
use crate::motor::{
    builds::State,
    cancel_any::{Reply, Request, Was, ENDED, OPERATION},
    first::{job_prefix, MIN_PREFIX},
};
use motor_protocol::TerminalRecord;
use std::path::Path;

pub(super) const ANY: &str = "--any";

fn parse(args: &[String]) -> Result<Request, String> {
    let rest: Vec<String> = args.iter().filter(|word| *word != ANY).cloned().collect();
    if args.len() - rest.len() == 1
        && rest
            .iter()
            .any(|word| word.starts_with("--force") || word.starts_with("--secret-file"))
    {
        return Err("--any needs neither --force nor --secret-file".into());
    }
    match rest.as_slice() {
        [word] if !word.starts_with('-') => job_prefix(word)
            .map(|job_id| Request { job_id })
            .ok_or_else(|| {
                format!("expected a job ID or at least its first {MIN_PREFIX} characters")
            }),
        _ => Err(unexpected_args(
            &rest,
            "cancel --any needs exactly one JOB_ID",
        )),
    }
}

fn line(reply: &Reply, home: Option<&Path>, now_ms: u64) -> String {
    let project = build_text::plain(reply.project.as_deref().unwrap_or("unknown project"));
    let folder = build_text::folder(reply.folder.as_deref(), home);
    match &reply.was {
        Was::Open { state, since_ms } => {
            let doing = match state {
                State::Waiting => match reply.platform.as_str() {
                    "macos" => "waiting for a macOS server",
                    "windows" => "waiting for a Windows server",
                    _ => "waiting for a Linux server",
                },
                State::Uploading => "uploading",
                State::Copying => "copying its files",
                State::Preparing => "preparing",
                State::Running => "running",
                State::Returning => "bringing back its files",
            };
            let time = build_text::since(*since_ms, now_ms);
            format!("cancelled: {project} ({folder}), was {doing} for {time}")
        }
        Was::Ended(terminal) => format!(
            "already finished: {project} ({folder}), {}",
            describe_outcome(terminal)
        ),
    }
}

/// Added to the line of a cancelled job when someone else ended it, so its
/// caller doesn't look for a reason in the build.
pub(super) fn who_cancelled(terminal: &TerminalRecord) -> String {
    terminal
        .refusal_detail
        .as_deref()
        .filter(|detail| detail.starts_with(ENDED))
        .map(|_| format!(": {ENDED}"))
        .unwrap_or_default()
}

/// Runs `cancel --any`, or returns `None` for the ordinary `cancel`.
pub(super) async fn run(args: &[String]) -> Option<u8> {
    if has_help(args, Command::Cancel) || !args.iter().any(|word| word == ANY) {
        return None;
    }
    let request = match parse(args) {
        Ok(request) => request,
        Err(message) => return Some(Command::Cancel.usage_error(message)),
    };
    let again = format!("ck motor cancel {} --any", request.job_id);
    if operator::refuses_worker("cancel", "end this build", &again) {
        return Some(EXIT_USAGE);
    }
    let reply = operator::call::<Reply>(OPERATION, request, "cancel any build").await;
    Some(match reply {
        Ok(reply) => {
            let home = std::env::home_dir();
            println!(
                "{}",
                line(&reply, home.as_deref(), crate::storage::now_ms())
            );
            0
        }
        Err(message) => {
            eprintln!("ck motor cancel: {message}");
            EXIT_REFUSED
        }
    })
}

#[cfg(test)]
mod tests;
