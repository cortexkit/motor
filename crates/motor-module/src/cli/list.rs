//! `ck motor list`: the builds of this computer that wait or run.

use super::{
    build_text,
    commands::{has_help, unknown_option, OptionKey},
    operator, split_option, Command, EXIT_REFUSED,
};
use crate::motor::builds::{Build, Reply, Request, State, OPERATION};
use std::{io, path::Path};

pub(super) const DETAILS: &str = "\
Shows the builds that this computer's ck-motor holds, whoever started them: first
those that have a server, then the waiting ones by platform. PLACE is the place
among this computer's waiting builds for the same platform; 1 is next. The oldest
goes first, but a build marked \"first\" stands before its project's others. Builds
of other computers and people aren't counted.

States:
  copying    its files are being copied here; it isn't in the line yet
  waiting    it waits for a server or for an earlier job; REASON says which
  uploading  it has a server, and its files are being sent
  preparing  its checkout is being set up on the server
  running    its command runs
  returning  its command has ended, and the files it returns are on their way
FOR is how long the build has been in that state. A waiting build counts from
when it was asked for. LIMIT is the time its command may run.

--json prints one object, {\"builds\": [...]}. Each build has job_id, state,
platform, project, folder (the full path), asked_at_ms and since_ms (Unix time in
milliseconds), time_limit_s, first and reason. A value that isn't known is null;
reason is null unless the build waits. A waiting build also has place.

Exit status: 0 with the list, also when it is empty; 200 when ck-motor can't
answer (the reason is on stderr); 204 for bad arguments.";

fn parse(args: &[String]) -> Result<(Request, bool), String> {
    let (mut request, mut json) = (Request::default(), false);
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let (option, inline) = split_option(word);
        match Command::List.option(option).map(|spec| spec.key) {
            Some(OptionKey::Json) if inline.is_none() => json = true,
            Some(OptionKey::Platform) if request.platform.is_none() => {
                let name = inline.or_else(|| words.next().map(String::as_str));
                request.platform = Some(
                    name.filter(|name| ["linux", "windows", "macos"].contains(name))
                        .ok_or("--platform needs linux, windows or macos")?
                        .into(),
                );
            }
            _ if word.starts_with('-') => return Err(unknown_option(word)),
            _ => return Err("list accepts only --platform NAME and --json".into()),
        }
    }
    Ok((request, json))
}

fn state(build: &Build) -> String {
    let name = match build.state {
        State::Waiting => "waiting",
        State::Uploading => "uploading",
        State::Copying => "copying",
        State::Preparing => "preparing",
        State::Running => "running",
        State::Returning => "returning",
    };
    // Going first only matters until the build has its server.
    if build.first && build.state == State::Waiting {
        format!("{name}, first")
    } else {
        name.into()
    }
}

fn reason(build: &Build, now_ms: u64) -> String {
    let mut reason = build.reason.clone().unwrap_or_default();
    if let Some(left) = build
        .gives_up_at_ms
        .and_then(|at_ms| at_ms.checked_sub(now_ms))
    {
        reason.push_str(&format!("; gives up in {}", build_text::span(left / 1000)));
    }
    reason
}

/// The start of the job ID, or all of it when another build in the list starts
/// the same: builds asked for in the same millisecond do.
fn job(build: &Build, builds: &[Build]) -> String {
    let id = build.job_id.to_string();
    let start = &id[..crate::motor::first::MIN_PREFIX];
    let same_start =
        |other: &Build| other.job_id != build.job_id && other.job_id.to_string().starts_with(start);
    if builds.iter().any(same_start) {
        id
    } else {
        start.into()
    }
}

pub(crate) fn text(reply: &Reply, home: Option<&Path>, now_ms: u64) -> String {
    if reply.builds.is_empty() {
        return "No builds are waiting or running.\n".into();
    }
    let header = [
        "JOB", "STATE", "PLACE", "PLATFORM", "PROJECT", "FOR", "LIMIT", "FOLDER", "REASON",
    ]
    .map(String::from);
    let rows: Vec<[String; 9]> = std::iter::once(header)
        .chain(reply.builds.iter().map(|build| {
            [
                job(build, &reply.builds),
                state(build),
                build.place.map_or("-".into(), |place| place.to_string()),
                build.platform.clone(),
                build_text::plain(build.project.as_deref().unwrap_or("-")),
                build_text::since(build.since_ms, now_ms),
                build.time_limit_s.map_or("-".into(), build_text::span),
                build_text::folder(build.folder.as_deref(), home),
                reason(build, now_ms),
            ]
        }))
        .collect();
    let widths: [usize; 9] = std::array::from_fn(|column| {
        rows.iter()
            .map(|row| row[column].chars().count())
            .max()
            .unwrap_or(0)
    });
    let mut text = String::new();
    for row in &rows {
        let line: Vec<_> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        text.push_str(line.join("  ").trim_end());
        text.push('\n');
    }
    text
}

pub async fn main(args: &[String]) -> u8 {
    let command = Command::List;
    if has_help(args, command) {
        return command.report(&command.help());
    }
    let (request, json) = match parse(args) {
        Ok(parsed) => parsed,
        Err(message) => return command.usage_error(message),
    };
    match operator::call::<Reply>(OPERATION, request, "list builds").await {
        Ok(reply) if json => command.json_status(io::stdout().lock(), io::stderr(), &reply, 0),
        Ok(reply) => {
            let home = std::env::home_dir();
            command.report(&text(&reply, home.as_deref(), crate::storage::now_ms()))
        }
        Err(message) => {
            eprintln!("ck motor list: {message}");
            EXIT_REFUSED
        }
    }
}

#[cfg(test)]
mod tests;
