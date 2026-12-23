//! `ck motor first JOB_ID`: among the waiting builds of a project, this one
//! goes first.

use super::{
    commands::{has_help, unexpected_args},
    direct_envelope, Command, SubcClient, EXIT_REFUSED, EXIT_USAGE,
};
use crate::motor::first::{job_prefix, Reply, Request, MIN_PREFIX, OPERATION};
use std::time::Duration;
use subc_client_rs::{CallError, CallOptions};

pub(super) const DETAILS: &str = "\
JOB_ID is a full job ID or at least its first 13 characters, as the waiting text
of a build shows them. The build must still wait for a server. It takes the
place of its project's oldest waiting build for the same platform (Linux, macOS
or Windows). Other projects' builds keep their places, and a running build is
never stopped. No job secret is needed.

Exit status: 0 when the build goes first, 200 when it can't (the reason is on
stderr), 204 for bad arguments or when a worker's shell runs it.";

/// The module may have to renew the account's sign-in and ask the broker a
/// second time, each step with its own 15-second limit.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Set to `1` by the agent's shell tool in the shells of its workers. A worker
/// doesn't know what else the project waits for, so whoever gave it the work
/// decides the order. This prevents mistakes, not misuse: anyone can unset it.
const WORKER_SHELL: &str = "AFT_GH_SHIM_WORKER";

fn parse(args: &[String]) -> Result<Request, String> {
    match args {
        [word] if !word.starts_with('-') => job_prefix(word)
            .map(|job_id| Request { job_id })
            .ok_or_else(|| {
                format!("expected a job ID or at least its first {MIN_PREFIX} characters")
            }),
        _ => Err(unexpected_args(args, "first needs exactly one JOB_ID")),
    }
}

fn success(reply: &Reply) -> String {
    let id = reply.job_id;
    match reply.ahead_of {
        0 => format!("{id} is the only waiting build of this project"),
        1 => format!("{id} goes first; 1 other build of this project waits behind it"),
        n => format!("{id} goes first; {n} other builds of this project wait behind it"),
    }
}

fn failure(error: &CallError) -> String {
    match error {
        CallError::Module(body) if body.code == "motor_op_not_permitted_for_principal" => {
            "the running ck-motor is too old to put a build first".into()
        }
        CallError::Module(body) => body.message.clone(),
        _ => format!("ck-motor gave no answer: {error}"),
    }
}

async fn put_first(request: &Request) -> Result<Reply, String> {
    let workspace =
        std::env::current_dir().map_err(|_| "the current directory is unavailable".to_owned())?;
    let client = SubcClient::connect(&workspace)
        .await
        .map_err(|message| format!("ck-motor can't be reached: {message}"))?;
    let route = client.route.lock().await;
    let bytes = client
        .consumer
        .request(
            &route.as_ref().expect("connected route").handle,
            direct_envelope(OPERATION, request, None),
            CallOptions {
                timeout: CALL_TIMEOUT,
                ..CallOptions::default()
            },
        )
        .await
        .map_err(|error| failure(&error))?;
    serde_json::from_slice(&bytes).map_err(|_| "ck-motor gave an unreadable answer".into())
}

pub async fn main(args: &[String]) -> u8 {
    let command = Command::First;
    if has_help(args, command) {
        print!("{}", command.help());
        return 0;
    }
    let request = match parse(args) {
        Ok(request) => request,
        Err(message) => return command.usage_error(message),
    };
    if std::env::var_os(WORKER_SHELL).is_some_and(|value| value == "1") {
        eprintln!(
            "ck motor first: ask the Fonso you work for to put this build first (ck motor first {})",
            args[0]
        );
        return EXIT_USAGE;
    }
    match put_first(&request).await {
        Ok(reply) => {
            println!("{}", success(&reply));
            0
        }
        Err(message) => {
            eprintln!("ck motor first: {message}");
            EXIT_REFUSED
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "01a29e4b-4fa9-7000-8000-000000000001";

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|word| (*word).into()).collect()
    }

    #[test]
    fn job_ids_and_prefixes_of_13_characters_are_accepted() {
        for (word, expected) in [
            (ID, ID),
            ("01a29e4b-4fa9", "01a29e4b-4fa9"),
            ("01A29E4B-4FA9-7", "01a29e4b-4fa9-7"),
        ] {
            assert_eq!(parse(&words(&[word])).unwrap().job_id, expected);
        }
        for args in [
            &[][..],
            &["01a29e4b-4fa"],
            &["01a29e4b4fa97"],
            &["01a29e4b-4fag"],
            &["01a29e4b-4fa9-7000-8000-0000000000011"],
            &[ID, ID],
        ] {
            assert!(parse(&words(args)).is_err(), "{args:?}");
        }
        assert_eq!(
            parse(&words(&["--bogus=private"])).err().unwrap(),
            "unknown option --bogus"
        );
    }

    #[test]
    fn success_counts_the_builds_that_wait_behind() {
        for (ahead_of, expected) in [
            (0, "is the only waiting build of this project"),
            (
                1,
                "goes first; 1 other build of this project waits behind it",
            ),
            (
                3,
                "goes first; 3 other builds of this project wait behind it",
            ),
        ] {
            let reply = Reply {
                job_id: ID.parse().unwrap(),
                ahead_of,
            };
            assert_eq!(success(&reply), format!("{ID} {expected}"));
        }
    }
}
