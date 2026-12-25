use super::*;
use motor_protocol::{Killed, Outcome, Uuid};

const ID: &str = "01a29e4b-4fa9-7000-8000-000000000001";

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|word| (*word).into()).collect()
}

#[test]
fn any_takes_one_job_id_and_nothing_else() {
    for args in [["--any", "01A29E4B-4FA9"], ["01a29e4b-4fa9", "--any"]] {
        assert_eq!(parse(&words(&args)).unwrap().job_id, "01a29e4b-4fa9");
    }
    for (args, expected) in [
        (&["--any"][..], "exactly one JOB_ID"),
        (&[ID, ID, "--any"], "exactly one JOB_ID"),
        (&["01a29e4b", "--any"], "at least its first 13 characters"),
        (&[ID, "--any", "--force"], "neither --force"),
        (&[ID, "--any", "--secret-file=x"], "neither --force"),
        (&[ID, "--any", "--bogus"], "unknown option --bogus"),
    ] {
        let message = parse(&words(args)).err().unwrap();
        assert!(message.contains(expected), "{args:?}: {message}");
    }
}

#[test]
fn the_line_names_project_folder_and_what_happened() {
    const NOW_MS: u64 = 1_798_000_000_000;
    let id: Uuid = ID.parse().unwrap();
    let line = |platform: &str, was: Was| {
        let reply = Reply {
            job_id: id,
            platform: platform.into(),
            project: Some("magic-context".into()),
            folder: Some("/home/me/work/tree-1".into()),
            was,
        };
        line(&reply, Some(Path::new("/home/me")), NOW_MS)
    };
    let open = |state| Was::Open {
        state,
        since_ms: NOW_MS - 41 * 60_000,
    };
    for (platform, state, expected) in [
        ("macos", State::Waiting, "waiting for a macOS server"),
        ("windows", State::Waiting, "waiting for a Windows server"),
        ("linux", State::Waiting, "waiting for a Linux server"),
        ("linux", State::Uploading, "uploading"),
        ("linux", State::Copying, "copying its files"),
        ("linux", State::Preparing, "preparing"),
        ("linux", State::Running, "running"),
        ("linux", State::Returning, "bringing back its files"),
    ] {
        assert_eq!(
            line(platform, open(state)),
            format!("cancelled: magic-context (~/work/tree-1), was {expected} for 41 min")
        );
    }
    let ended = TerminalRecord::new(id, Outcome::Exit { code: 3 }, 0, 0, 0);
    assert_eq!(
        line("linux", Was::Ended(Box::new(ended))),
        format!("already finished: magic-context (~/work/tree-1), exit 3 (job_id={ID})")
    );
}

#[test]
fn a_cancelled_run_says_who_ended_it() {
    let mut terminal =
        TerminalRecord::new(ID.parse().unwrap(), Outcome::Signal { signal: 15 }, 0, 0, 0);
    terminal.killed = Some(Killed::Cancel);
    let shown = |terminal: &TerminalRecord| {
        let mut err = Vec::new();
        assert_eq!(
            super::super::settle(terminal, &mut err),
            super::super::EXIT_CANCELLED
        );
        String::from_utf8(err).unwrap()
    };
    assert_eq!(
        shown(&terminal),
        format!("ck motor run: job_id={ID} was cancelled\n")
    );
    terminal.refusal_detail = Some(ENDED.into());
    assert_eq!(
        shown(&terminal),
        format!("ck motor run: job_id={ID} was cancelled: ended with `ck motor cancel --any` on this computer\n")
    );
}
