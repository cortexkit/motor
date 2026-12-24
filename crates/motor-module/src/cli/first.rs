//! `ck motor first JOB_ID`: among the waiting builds of a project, this one
//! goes first.

use super::{
    commands::{has_help, unexpected_args},
    operator, Command, EXIT_REFUSED, EXIT_USAGE,
};
use crate::motor::first::{job_prefix, Reply, Request, MIN_PREFIX, OPERATION};

pub(super) const DETAILS: &str = "\
JOB_ID is a full job ID or at least its first 13 characters, as the waiting text
of a build shows them. The build must still wait for a server. It takes the
place of its project's oldest waiting build for the same platform (Linux, macOS
or Windows). Other projects' builds keep their places, and a running build is
never stopped. No job secret is needed.

Exit status: 0 when the build goes first, 200 when it can't (the reason is on
stderr), 204 for bad arguments or when a worker's shell runs it.";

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
    let again = format!("ck motor first {}", args[0]);
    if operator::refuses_worker("first", "put this build first", &again) {
        return EXIT_USAGE;
    }
    match operator::call(OPERATION, &request, "put a build first").await {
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
