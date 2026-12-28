use super::*;
use crate::{
    cli::list::text,
    hosted::{RunDelivery, PROJECT_FIRST_LABEL, WORKSPACE_BUSY_LABEL},
    motor::{first::tests::Rig, progress::Reporter, wait_cause::LeaseWait},
    storage::history::Pending,
};
use motor_protocol::{Outcome, RunRequest, TerminalRecord};
use std::path::Path;

const ASKED_MS: u64 = 1_798_000_000_000;

/// The ID of a job submitted `minutes` after [`ASKED_MS`].
fn id(minutes: u64) -> Uuid {
    let hex = format!("{:012x}", ASKED_MS + minutes * 60_000);
    format!("{}-{}-7000-8000-000000000001", &hex[..8], &hex[8..])
        .parse()
        .unwrap()
}

fn lease(id: Uuid, platform: &str) -> motor_lease::LeaseRequest {
    let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    motor_lease::LeaseRequest {
        job_id: id.to_string(),
        vcpus: 4,
        platform: platform.into(),
        net: false,
        workspace_key_hash: "a".repeat(43),
        repo_hash: "a".repeat(43),
        placement_hint: None,
        avoid_host: None,
        timeout_s: 3600,
        requester_jwk: motor_lease::RequesterJwk::from_key(&key.verifying_key()),
        allow_spill: Some(false),
        mem_mib: None,
        placement: None,
        queue_key: None,
        client: None,
        wait_s: None,
    }
}

/// A job that asked for a server and has none yet.
fn waiting(rig: &Rig, minutes: u64, platform: &str) -> Uuid {
    let id = rig.waiting(&id(minutes).to_string());
    rig.update(id, |route| route.lease_request = Some(lease(id, platform)));
    let request = RunRequest::new(
        "/home/me/work/tree-1",
        "/home/me/work/app",
        "/",
        "secret-word",
    );
    rig.motor
        .storage
        .history_pending(id, Pending::new(&request, "direct", ASKED_MS));
    rig.motor
        .storage
        .retain_job(id, Some("/home/me/work/tree-1".into()))
        .unwrap();
    id
}

fn place(rig: &Rig, id: Uuid) {
    rig.update(id, |route| {
        route.placement = Some(motor_lease::Placement {
            host: "rack7-host".into(),
            vm: Some("vm-31".into()),
        });
        route.endpoint = Some("198.51.100.7:22".into());
    });
}

fn list(rig: &Rig) -> Vec<Build> {
    rig.motor.builds(&Request::default()).builds
}

#[tokio::test]
async fn neither_the_text_nor_the_json_says_anything_about_servers_or_other_builds() {
    let rig = Rig::new().await;
    let mut submissions = Vec::new();
    let mut wait = |id: Uuid, label: &str| {
        let reporter = Reporter::new(true, 4);
        reporter.report_hosted_lease_wait(Some(LeaseWait {
            cause: WaitCause::from_text(label),
            text: label.into(),
        }));
        submissions.push(
            rig.motor
                .observe_health_submission(id, Platform::Linux, reporter),
        );
    };
    let figures = "a job may ask for at most 48 vCPUs and 96 GiB memory";
    wait(
        waiting(&rig, 0, "linux-x64"),
        &format!("a free Linux server ({figures}); at most 2 vCPUs can start sooner"),
    );
    let macos = waiting(&rig, 1, "macos-arm64");
    wait(
        macos,
        "a free macOS server (the broker has no free capacity); 5 builds ahead; \
         the server is reserved, until 05:40 UTC at the latest",
    );
    wait(
        waiting(&rig, 2, "linux-x64"),
        &format!("{PROJECT_FIRST_LABEL}: 01a29e4c-0000; 5 builds ahead"),
    );
    wait(
        waiting(&rig, 3, "linux-x64"),
        &format!("{WORKSPACE_BUSY_LABEL}; 5 builds ahead"),
    );
    let placed = waiting(&rig, 4, "linux-x64");
    place(&rig, placed);
    rig.motor
        .storage
        .save_resume(
            macos,
            Some(serde_json::json!({
                "request": {"command": "secret-word", "env": {"NAME": "secret-word"}},
                "capture": {},
            })),
        )
        .unwrap();
    let builds = list(&rig);
    assert_eq!(builds.len(), 5);
    let reasons: Vec<_> = builds.iter().map(|build| build.reason.as_deref()).collect();
    assert_eq!(
        reasons,
        [
            None,
            Some("waiting for a free Linux server"),
            Some("another build of this project goes first"),
            Some("waiting for an earlier job on this checkout"),
            Some("waiting for a free macOS server"),
        ]
    );
    let reply = Reply { builds };
    let json = serde_json::to_string(&reply).unwrap();
    let text = text(&reply, None, ASKED_MS + 600_000);
    for shown in [&json, &text] {
        assert!(shown.contains("app") && shown.contains("tree-1"), "{shown}");
        for hidden in [
            "rack7",
            "vm-31",
            "198.51",
            "ahead",
            "reserved",
            "vCPU",
            "GiB",
            "broker",
            "capacity",
            "05:40",
            "queue-key",
            "01a29e4c",
            "sooner",
            "secret",
        ] {
            assert!(!shown.contains(hidden), "{hidden} is in {shown}");
        }
    }
}

#[tokio::test]
async fn builds_with_a_server_come_first_then_the_waiting_ones_by_platform_and_age() {
    let rig = Rig::new().await;
    // Submitted in another order than they are listed.
    let macos = waiting(&rig, 0, "macos-arm64");
    let old = waiting(&rig, 1, "linux-x64");
    let windows = waiting(&rig, 2, "windows-x64");
    let new = waiting(&rig, 3, "linux-x64");
    let running = waiting(&rig, 4, "linux-x64");
    place(&rig, running);
    rig.update(running, |route| {
        route.run_delivery = RunDelivery::Sent;
        route.started_at_ms = Some(ASKED_MS + 300_000);
    });
    let uploading = waiting(&rig, 5, "windows-x64");
    place(&rig, uploading);
    rig.update(uploading, |route| {
        route.run_delivery = RunDelivery::Sent;
        route.placement_wait_ms = Some(60_000);
    });
    let ended = waiting(&rig, 6, "linux-x64");
    rig.motor
        .storage
        .local_terminal(TerminalRecord::new(
            ended,
            Outcome::Exit { code: 0 },
            0,
            0,
            0,
        ))
        .unwrap();
    rig.motor.storage.mark_went_first(new).unwrap();
    let builds = list(&rig);
    let order: Vec<_> = builds
        .iter()
        .map(|build| (build.job_id, build.state, build.first))
        .collect();
    assert_eq!(
        order,
        [
            (running, State::Running, false),
            (uploading, State::Uploading, false),
            (new, State::Waiting, true),
            (old, State::Waiting, false),
            (windows, State::Waiting, false),
            (macos, State::Waiting, false),
        ]
    );
    assert_eq!(
        builds[0],
        Build {
            job_id: running,
            state: State::Running,
            platform: "linux".into(),
            project: Some("app".into()),
            folder: Some("/home/me/work/tree-1".into()),
            asked_at_ms: ASKED_MS + 240_000,
            since_ms: ASKED_MS + 300_000,
            time_limit_s: Some(3600),
            first: false,
            reason: None,
            gives_up_at_ms: None,
            place: None,
        }
    );
    let limit_ms = rig.motor.storage.job(old).unwrap().queue_wait_limit_s * 1000;
    assert_eq!(
        builds[3].gives_up_at_ms,
        Some(builds[3].asked_at_ms + limit_ms)
    );
    // A long wait doesn't count as a long upload.
    assert_eq!(builds[1].since_ms, builds[1].asked_at_ms + 60_000);
    let only_windows = rig.motor.builds(&Request {
        platform: Some("windows".into()),
    });
    let ids: Vec<_> = only_windows.builds.iter().map(|b| b.job_id).collect();
    assert_eq!(ids, [uploading, windows]);
    let shown = text(
        &Reply { builds },
        Some(Path::new("/home/me")),
        ASKED_MS + 45 * 60_000,
    );
    assert!(shown.contains("~/work/tree-1"), "{shown}");
}

fn places(rig: &Rig) -> Vec<(Uuid, Option<u64>)> {
    let builds = list(rig);
    builds.iter().map(|b| (b.job_id, b.place)).collect()
}

/// Builds of another repository, as the broker tells projects apart.
fn other_project(rig: &Rig, id: Uuid) {
    rig.update(id, |route| {
        route.lease_request.as_mut().unwrap().repo_hash = "b".repeat(43);
    });
}

#[tokio::test]
async fn a_waiting_build_shows_its_place_among_the_waiting_builds_of_its_platform() {
    let rig = Rig::new().await;
    let running = waiting(&rig, 0, "linux-x64");
    place(&rig, running);
    rig.update(running, |route| {
        route.run_delivery = RunDelivery::Sent;
        route.started_at_ms = Some(ASKED_MS + 300_000);
    });
    let copying = waiting(&rig, 1, "linux-x64");
    rig.update(copying, |route| route.lease_attempted = false);
    let _submission =
        rig.motor
            .observe_health_submission(copying, Platform::Linux, Reporter::new(true, 4));
    let [oldest, second, third, last] =
        [2, 4, 5, 6].map(|minutes| waiting(&rig, minutes, "linux-x64"));
    let other = waiting(&rig, 3, "linux-x64");
    other_project(&rig, other);
    let macos = waiting(&rig, 7, "macos-arm64");
    let expected = |line: [Uuid; 5]| {
        let mut builds = vec![(running, None)];
        builds.extend(line.into_iter().zip((1..).map(Some)));
        builds.extend([(macos, Some(1)), (copying, None)]);
        builds
    };
    assert_eq!(places(&rig), expected([oldest, other, second, third, last]));
    // The build put first and the project's oldest one change places. The other
    // project's build keeps its own.
    rig.motor.storage.mark_went_first(third).unwrap();
    assert_eq!(places(&rig), expected([third, other, second, oldest, last]));
    // A project has one first build at a time.
    rig.motor.storage.mark_went_first(last).unwrap();
    assert_eq!(places(&rig), expected([last, other, second, third, oldest]));
    assert!(!rig.motor.storage.job(third).unwrap().went_first);
    // Another project's first build changes nothing here.
    rig.motor.storage.mark_went_first(other).unwrap();
    assert_eq!(places(&rig), expected([last, other, second, third, oldest]));
    assert!(rig.motor.storage.job(last).unwrap().went_first);
    // A list for one platform shows the same places.
    let only_macos = rig.motor.builds(&Request {
        platform: Some("macos".into()),
    });
    assert_eq!(only_macos.builds[0].place, Some(1));
}

#[tokio::test]
async fn the_restart_is_the_reason_only_until_the_build_asks_for_a_server_again() {
    let rig = Rig::new().await;
    let resumed = waiting(&rig, 0, "linux-x64");
    // Its files were copied before the restart.
    rig.motor
        .storage
        .save_resume(resumed, Some(serde_json::json!({"capture": {}})))
        .unwrap();
    let _submission = rig.motor.restart_submission(resumed).unwrap();
    let _seen =
        rig.motor
            .observe_health_submission(resumed, Platform::Linux, Reporter::new(true, 4));
    for (asked, reason) in [
        (false, restart::NOTICE),
        (true, "waiting for a free Linux server"),
    ] {
        rig.update(resumed, |route| {
            route.lease_attempted = asked;
            route.lease_queue_key = Some("key".into());
        });
        assert_eq!(list(&rig)[0].reason.as_deref(), Some(reason));
        let status = rig.motor.job_status(resumed).await.unwrap();
        assert_eq!(status.state, "queued");
        assert_eq!(
            status.waiting_on.as_deref() == Some(restart::NOTICE),
            !asked
        );
    }
}

#[tokio::test]
async fn files_still_being_copied_here_are_not_a_wait_for_a_server() {
    let rig = Rig::new().await;
    let id = waiting(&rig, 0, "linux-x64");
    rig.update(id, |route| route.lease_attempted = false);
    let _submission =
        rig.motor
            .observe_health_submission(id, Platform::Linux, Reporter::new(true, 4));
    assert_eq!(list(&rig)[0].state, State::Copying);
    let newer = waiting(&rig, 1, "linux-x64");
    let order: Vec<_> = list(&rig).iter().map(|build| build.job_id).collect();
    assert_eq!(order, [newer, id]);
    rig.motor
        .storage
        .save_resume(id, Some(serde_json::json!({"request": {}, "capture": {}})))
        .unwrap();
    assert_eq!(list(&rig)[0].state, State::Waiting);
}

#[tokio::test]
async fn a_build_whose_files_are_on_their_way_is_no_longer_running() {
    let rig = Rig::new().await;
    let id = waiting(&rig, 0, "linux-x64");
    place(&rig, id);
    rig.update(id, |route| {
        route.run_delivery = RunDelivery::Sent;
        route.started_at_ms = Some(ASKED_MS);
    });
    let _submission =
        rig.motor
            .observe_health_submission(id, Platform::Linux, Reporter::new(true, 4));
    assert_eq!(list(&rig)[0].state, State::Running);
    rig.motor.report_file_part(id);
    let first = list(&rig).remove(0);
    assert_eq!(first.state, State::Returning);
    assert!(first.since_ms > ASKED_MS);
    rig.motor.report_file_part(id);
    assert_eq!(list(&rig), [first]);
}

#[test]
fn an_unknown_wait_text_is_never_copied() {
    for (platform, server) in [
        ("linux", "Linux"),
        ("windows", "Windows"),
        ("macos", "macOS"),
    ] {
        for label in [None, Some("host rack7 is full"), Some("permits")] {
            assert_eq!(
                reason(platform, label.map(WaitCause::from_text)),
                format!("waiting for a free {server} server")
            );
        }
    }
    assert_eq!(
        reason("linux", Some(WaitCause::from_text("workspace owner"))),
        "waiting for an earlier job on this checkout"
    );
    assert_eq!(
        reason(
            "linux",
            Some(WaitCause::from_text("sibling checkout owner"))
        ),
        "waiting for an earlier job on a sibling checkout"
    );
    assert_eq!(
        reason(
            "linux",
            Some(WaitCause::from_text(crate::hosted::CUT_UPLOAD_LABEL))
        ),
        crate::hosted::CUT_UPLOAD_LABEL
    );
}
