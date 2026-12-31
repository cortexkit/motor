use super::*;

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|word| (*word).into()).collect()
}

const ASKED_MS: u64 = 1_798_000_000_000;

fn builds() -> Reply {
    let build = Build {
        job_id: "01a2a1b2-3c4d-7000-8000-000000000001".parse().unwrap(),
        state: State::Running,
        platform: "linux".into(),
        project: Some("app".into()),
        folder: Some("/home/me/work/app".into()),
        asked_at_ms: ASKED_MS,
        since_ms: ASKED_MS + 120_000,
        time_limit_s: Some(3600),
        first: false,
        reason: None,
        gives_up_at_ms: None,
        place: None,
    };
    let waiting = Build {
        job_id: "01a2a1b4-0011-7000-8000-000000000002".parse().unwrap(),
        state: State::Waiting,
        platform: "macos".into(),
        project: Some("magic-context".into()),
        since_ms: ASKED_MS,
        time_limit_s: None,
        first: true,
        reason: Some("waiting for a free macOS server".into()),
        gives_up_at_ms: Some(ASKED_MS + 2 * 3_600_000),
        place: Some(3),
        ..build.clone()
    };
    Reply {
        builds: vec![build, waiting],
    }
}

#[test]
fn the_table_has_one_row_per_build() {
    assert_eq!(
        text(&builds(), Some(Path::new("/home/me")), ASKED_MS + 41 * 60_000),
        "\
JOB            STATE           PLACE  PLATFORM  PROJECT        FOR     LIMIT  FOLDER      REASON
01a2a1b2-3c4d  running         -      linux     app            39 min  1 h    ~/work/app
01a2a1b4-0011  waiting, first  3      macos     magic-context  41 min  -      ~/work/app  waiting for a free macOS server; gives up in 1 h 19 min
"
    );
    assert_eq!(
        text(&Reply { builds: vec![] }, None, ASKED_MS),
        "No builds are waiting or running.\n"
    );
}

#[test]
fn builds_asked_for_in_the_same_millisecond_show_their_whole_job_ids() {
    let mut reply = builds();
    let twin = "01a2a1b2-3c4d-7000-8000-000000000003";
    reply.builds.push(Build {
        job_id: twin.parse().unwrap(),
        ..reply.builds[0].clone()
    });
    let table = text(&reply, None, ASKED_MS);
    let jobs: Vec<_> = table
        .lines()
        .skip(1)
        .map(|line| line.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(
        jobs,
        [
            "01a2a1b2-3c4d-7000-8000-000000000001",
            "01a2a1b4-0011",
            twin
        ]
    );
}

/// `--json` is documented, so a renamed or missing member breaks its readers.
#[test]
fn the_json_object_keeps_its_documented_shape() {
    let mut value = serde_json::to_value(builds()).unwrap();
    assert_eq!(
        value["builds"][0].take(),
        serde_json::json!({
            "job_id": "01a2a1b2-3c4d-7000-8000-000000000001",
            "state": "running",
            "platform": "linux",
            "project": "app",
            "folder": "/home/me/work/app",
            "asked_at_ms": ASKED_MS,
            "since_ms": ASKED_MS + 120_000,
            "time_limit_s": 3600,
            "first": false,
            "reason": null,
            "gives_up_at_ms": null,
        })
    );
    assert_eq!(value["builds"][1]["place"], 3);
    assert_eq!(
        serde_json::to_string(&Reply { builds: vec![] }).unwrap(),
        r#"{"builds":[]}"#
    );
}

#[test]
fn the_platform_and_json_options_are_read() {
    for (args, platform, json) in [
        (&[][..], None, false),
        (&["--json"], None, true),
        (&["--platform", "macos"], Some("macos"), false),
        (&["--platform=windows", "--json"], Some("windows"), true),
    ] {
        let (request, wants_json) = parse(&words(args)).unwrap();
        assert_eq!(request.platform.as_deref(), platform);
        assert_eq!(wants_json, json);
    }
    for args in [
        &["--platform"][..],
        &["--platform", "solaris"],
        &["--platform", "linux", "--platform", "macos"],
        &["--bogus"],
        &["01a2a1b2-3c4d"],
    ] {
        assert!(parse(&words(args)).is_err(), "{args:?}");
    }
}

#[test]
fn the_help_explains_every_state_that_the_list_shows() {
    for state in [
        State::Waiting,
        State::Uploading,
        State::Copying,
        State::Preparing,
        State::Running,
        State::Returning,
    ] {
        let build = Build {
            state,
            first: false,
            ..builds().builds.remove(0)
        };
        let line = format!("\n  {:<11}", super::state(&build));
        assert!(DETAILS.contains(&line), "{line}");
    }
}
