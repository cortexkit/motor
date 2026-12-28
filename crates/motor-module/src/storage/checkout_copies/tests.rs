use super::*;
use cortexkit_test_support::ScratchDir;
use motor_protocol::{Outcome, TerminalRecord};
use serde_json::Value;

pub(crate) fn lease_body(id: Uuid) -> LeaseRequest {
    LeaseRequest {
        job_id: id.to_string(),
        vcpus: 2,
        platform: "linux-x64".into(),
        net: false,
        workspace_key_hash: motor_lease::base64url(&[1; 32]),
        repo_hash: motor_lease::base64url(&[2; 32]),
        placement_hint: None,
        avoid_host: None,
        timeout_s: 30,
        requester_jwk: motor_lease::RequesterJwk::from_key(
            &ed25519_dalek::SigningKey::from_bytes(&[3; 32]).verifying_key(),
        ),
        allow_spill: Some(true),
        mem_mib: None,
        placement: None,
        queue_key: Some(id.to_string()),
        client: None,
        wait_s: None,
    }
}

fn assign(storage: &Storage, checkout: &str, expected: Option<u8>) -> Uuid {
    assign_on(storage, "linux-x64", checkout, expected)
}

fn assign_on(storage: &Storage, platform: &str, checkout: &str, expected: Option<u8>) -> Uuid {
    let id = Uuid::now_v7();
    storage.create(id, 30, None, None, false).unwrap();
    storage
        .hosted_route(id, crate::HostedJobState::new(&crate::Config::default()))
        .unwrap();
    let hashes = workspace_hashes(&[4; 32], checkout);
    let mut body = lease_body(id);
    body.platform = platform.into();
    storage
        .assign_checkout_copy(id, checkout, &hashes, &mut body)
        .unwrap();
    let state = storage.job(id).unwrap().hosted.unwrap();
    assert_eq!(state.workspace_slot, expected);
    assert_eq!(state.lease_request, Some(body.clone()));
    assert_eq!(
        body.workspace_key_hash,
        hashes[usize::from(expected.unwrap_or(1) - 1)]
    );
    id
}

#[test]
fn checkout_copies_choose_lowest_least_loaded_and_free_at_terminal() {
    let scratch = ScratchDir::new("checkout-copies");
    let storage = Storage::open(&scratch.join("state")).unwrap();
    let checkout = scratch.path().to_str().unwrap();
    let first = assign(&storage, checkout, None);
    let second = assign(&storage, checkout, Some(2));
    assign(&storage, checkout, Some(3));
    assign(&storage, checkout, Some(4));
    assign(&storage, checkout, None); // All copies equally loaded.
    assign(&storage, checkout, Some(2)); // Copies 2-4 are least loaded.

    storage
        .local_terminal(TerminalRecord::new(
            second,
            Outcome::Exit { code: 0 },
            0,
            0,
            0,
        ))
        .unwrap();
    assign(&storage, checkout, Some(2)); // Copy 2's count drops into the lowest tie.

    let other = scratch.join("another");
    std::fs::create_dir(&other).unwrap();
    assign(&storage, other.to_str().unwrap(), None);
    storage
        .local_terminal(TerminalRecord::new(
            first,
            Outcome::Exit { code: 0 },
            0,
            0,
            0,
        ))
        .unwrap();
    let history = std::fs::read_dir(scratch.join("state/history"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap();
    let text = std::fs::read_to_string(history).unwrap();
    let rows: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["job_id"], second.to_string());
    assert_eq!(rows[0]["checkout_copy"], 2);
    assert_eq!(rows[1]["job_id"], first.to_string());
    assert!(rows[1].get("checkout_copy").is_none());
}

#[test]
fn macos_and_windows_jobs_keep_the_first_hash_and_take_no_linux_copy() {
    let scratch = ScratchDir::new("checkout-copies-platforms");
    let storage = Storage::open(&scratch.join("state")).unwrap();
    let checkout = scratch.path().to_str().unwrap();
    assign_on(&storage, "macos-arm64", checkout, None);
    assign_on(&storage, "windows-x64", checkout, None);
    // The first Linux job still gets the copy that its last one left warm.
    assign(&storage, checkout, None);
    assign(&storage, checkout, Some(2));
    assign_on(&storage, "macos-arm64", checkout, None);
    assign_on(&storage, "windows-x64", checkout, None);
    assign(&storage, checkout, Some(3));
}

#[test]
fn checkout_copy_counts_and_lease_bodies_survive_store_reopen() {
    let scratch = ScratchDir::new("checkout-copy-reopen");
    let root = scratch.join("state");
    let checkout = scratch.path().to_str().unwrap();
    let storage = Storage::open(&root).unwrap();
    assign(&storage, checkout, None);
    let second = assign(&storage, checkout, Some(2));
    let body = storage
        .job(second)
        .unwrap()
        .hosted
        .unwrap()
        .lease_request
        .unwrap();
    storage.shutdown().unwrap();
    drop(storage);

    let storage = Storage::open(&root).unwrap();
    let saved = storage.job(second).unwrap().hosted.unwrap();
    assert_eq!(saved.workspace_slot, Some(2));
    assert_eq!(
        saved.lease_request.unwrap().workspace_key_hash,
        body.workspace_key_hash
    );
    assign(&storage, checkout, Some(3));
}

#[test]
fn checkout_copy_assignment_logs_alt_copy_and_total_in_flight_once() {
    let scratch = ScratchDir::new("checkout-copy-assignment-log");
    let storage = Storage::open(&scratch.join("state")).unwrap();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let checkout = scratch.path().to_str().unwrap();
    assign(&storage, checkout, None);
    let second = assign(&storage, checkout, Some(2));
    let text = logs.text();
    let assignments: Vec<_> = text
        .lines()
        .filter(|line| line.contains("hosted checkout copy assigned"))
        .collect();
    let [assignment] = assignments.as_slice() else {
        panic!("expected one assignment: {text}")
    };
    assert!(assignment.contains("INFO"), "{assignment}");
    assert!(
        assignment.contains(&format!("job_id={second}")),
        "{assignment}"
    );
    assert!(assignment.contains("checkout_copy=2"), "{assignment}");
    assert!(assignment.contains("in_flight=2"), "{assignment}");
}

#[test]
fn a_waiting_build_changes_its_copy_only_for_one_that_fewer_builds_hold() {
    let scratch = ScratchDir::new("checkout-copy-again");
    let root = scratch.join("state");
    let storage = Storage::open(&root).unwrap();
    let checkout = scratch.path().to_str().unwrap();
    let hashes = workspace_hashes(&[4; 32], checkout);
    let on = |id, host: &str| {
        storage
            .hosted_update(id, |route| {
                route.placement = Some(motor_lease::Placement {
                    host: host.into(),
                    vm: None,
                });
            })
            .unwrap();
    };
    let first = assign(&storage, checkout, None);
    let others = [2, 3, 4].map(|copy| assign(&storage, checkout, Some(copy)));
    for id in [first, others[0], others[1], others[2]] {
        on(id, "server");
    }
    let fifth = assign(&storage, checkout, None);
    let sixth = assign(&storage, checkout, Some(2));
    assert!(!storage.better_checkout_copy(fifth, false));
    assert!(!storage.better_checkout_copy(fifth, true));
    // A build that has a server keeps its copy whatever becomes free.
    assert!(!storage.better_checkout_copy(first, true));

    // An overflow machine leaves the copies on the servers free.
    on(others[2], "boat:1");
    assert!(storage.better_checkout_copy(fifth, false));
    let mut body = storage
        .job(fifth)
        .unwrap()
        .hosted
        .unwrap()
        .lease_request
        .unwrap();
    // A booking that was asked for keeps the copy it named.
    storage
        .hosted_update(fifth, |route| route.lease_attempted = true)
        .unwrap();
    let asked = body.clone();
    storage
        .choose_checkout_copy_again(fifth, &hashes, false, &mut body)
        .unwrap();
    assert_eq!(body, asked);
    storage
        .hosted_update(fifth, |route| route.lease_attempted = false)
        .unwrap();
    storage
        .choose_checkout_copy_again(fifth, &hashes, false, &mut body)
        .unwrap();
    assert_eq!(body.workspace_key_hash, hashes[3]);
    storage.shutdown().unwrap();
    drop(storage);

    let storage = Storage::open(&root).unwrap();
    let saved = storage.job(fifth).unwrap().hosted.unwrap();
    assert_eq!(saved.workspace_slot, Some(4));
    assert_eq!(
        saved.lease_request.unwrap().workspace_key_hash,
        body.workspace_key_hash
    );
    // The fourth copy counts as taken once the fifth build has it.
    storage
        .hosted_update(fifth, |route| {
            route.placement = Some(motor_lease::Placement {
                host: "server".into(),
                vm: None,
            });
        })
        .unwrap();
    assert!(!storage.better_checkout_copy(sixth, false));
}
