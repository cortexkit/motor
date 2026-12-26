//! Deleting checkout disks that no job has used for 30 days.
use super::*;
use crate::state::jobs::storage::UNUSED_DISK_MS;

const HOUR_MS: u64 = 60 * 60 * 1000;
const DAY_MS: u64 = 24 * HOUR_MS;
/// The server's clock when a test begins.
const NOW: u64 = 1_800_000_000_000;

/// Adds an idle checkout disk. `last_used_ms` is `None` if nobody wrote it down.
fn insert_disk(runtime: &Runtime, id: &str, last_used_ms: Option<u64>) {
    let mut disk = json!({"sub": claims(JOB).sub, "workspace_key_hash": id, "queue": [],
        "attached_job": null, "quarantined": false});
    if let Some(at) = last_used_ms {
        disk["storage"] = json!({"cap_bytes": 1024, "last_used_ms": at,
            "growth_reservation_bytes": 0});
    }
    let disk = serde_json::from_value(disk).unwrap();
    let mut host = runtime.host.lock().unwrap();
    host.snapshot.per_job.disks.insert(id.into(), disk);
}

fn last_use(runtime: &Runtime, id: &str) -> u64 {
    let host = runtime.host.lock().unwrap();
    let disk = &host.snapshot.per_job.disks[id];
    disk.storage.as_ref().unwrap().last_used_ms
}

fn deletions(fake: &Fake) -> Vec<String> {
    let calls = fake.calls.lock().unwrap();
    calls
        .iter()
        .filter_map(|call| call.strip_prefix("delete:").map(str::to_owned))
        .collect()
}

#[test]
fn disks_unused_for_thirty_days_go_a_few_at_a_time_and_oldest_first() {
    let (runtime, fake, _storage) = fixture();
    let old = NOW - UNUSED_DISK_MS;
    insert_disk(&runtime, "third", Some(old));
    insert_disk(&runtime, "first", Some(old - 5 * DAY_MS));
    insert_disk(&runtime, "second", Some(old - DAY_MS));
    insert_disk(&runtime, "younger", Some(old + 30_000));
    let logs = crate::test_logs::capture(|| runtime.delete_unused_disks_at(NOW, 0).unwrap());
    assert_eq!(deletions(&fake), ["first", "second"]);
    let lines: Vec<_> = logs
        .iter()
        .filter(|line| line.contains("unused_workspace_disk_deleted"))
        .collect();
    assert_eq!(lines.len(), 2, "{logs:?}");
    assert!(lines[0].contains("first") && lines[0].contains("unused_days=35"));
    assert!(lines[1].contains("second") && lines[1].contains("unused_days=31"));
    runtime
        .delete_unused_disks_at(NOW + 10_000, 10_000)
        .unwrap();
    assert_eq!(deletions(&fake), ["first", "second", "third"]);
    runtime
        .delete_unused_disks_at(NOW + 20_000, 20_000)
        .unwrap();
    assert_eq!(deletions(&fake).len(), 3);
    {
        let host = runtime.host.lock().unwrap();
        let disks = &host.snapshot.per_job.disks;
        assert!(disks["third"].deleted && !disks["third"].workspace_deletion_pending());
        assert!(!disks["younger"].deleted);
    }
    runtime
        .delete_unused_disks_at(NOW + 30_000, 30_000)
        .unwrap();
    assert_eq!(deletions(&fake), ["first", "second", "third", "younger"]);
}

#[test]
fn the_paced_pass_of_the_tick_deletes_an_unused_disk() {
    let (runtime, fake, _storage) = fixture();
    let now = unix_ms();
    insert_disk(&runtime, "old", Some(now - UNUSED_DISK_MS));
    insert_disk(&runtime, "used", Some(now - DAY_MS));
    runtime.tick_jobs(now).unwrap();
    assert_eq!(deletions(&fake), ["old"]);
}

#[test]
fn a_clock_that_jumps_ahead_deletes_nothing_and_only_seen_time_counts() {
    let (runtime, fake, _storage) = fixture();
    let used = NOW - 10 * DAY_MS;
    insert_disk(&runtime, "disk", Some(used));
    runtime.delete_unused_disks_at(NOW, 0).unwrap();
    let year = 365 * DAY_MS;
    let logs = crate::test_logs::capture(|| {
        runtime
            .delete_unused_disks_at(NOW + year + 10_000, 10_000)
            .unwrap();
    });
    assert_eq!(deletions(&fake), [""; 0]);
    assert_eq!(last_use(&runtime, "disk"), used + year);
    assert!(
        logs.iter()
            .any(|l| l.contains("unused_disk_clock_corrected")),
        "{logs:?}"
    );
    // The ten days from before the jump still count.
    let rest = 20 * DAY_MS;
    runtime
        .delete_unused_disks_at(NOW + year + rest - 1, rest - 1)
        .unwrap();
    assert_eq!(deletions(&fake), [""; 0]);
    runtime
        .delete_unused_disks_at(NOW + year + rest, rest)
        .unwrap();
    assert_eq!(deletions(&fake), ["disk"]);
}

#[test]
fn time_in_which_the_host_was_not_running_does_not_count() {
    for (stopped, deleted) in [(HOUR_MS / 2, true), (7 * DAY_MS, false)] {
        let (runtime, fake, _storage) = fixture();
        let used = NOW - UNUSED_DISK_MS;
        insert_disk(&runtime, "disk", Some(used));
        runtime.host.lock().unwrap().prior_alive_ms = NOW - stopped;
        runtime.delete_unused_disks_at(NOW, 0).unwrap();
        assert_eq!(!deletions(&fake).is_empty(), deleted);
        if !deleted {
            assert_eq!(last_use(&runtime, "disk"), used + stopped);
            runtime
                .delete_unused_disks_at(NOW + stopped, stopped)
                .unwrap();
            assert_eq!(deletions(&fake), ["disk"]);
        }
    }
}

#[test]
fn a_last_use_that_is_unknown_or_in_the_future_counts_from_now_on() {
    let (runtime, fake, _storage) = fixture();
    insert_disk(&runtime, "future", Some(NOW + 400 * DAY_MS));
    insert_disk(&runtime, "unknown", None);
    insert_disk(&runtime, "zero", Some(0));
    runtime.delete_unused_disks_at(NOW, 0).unwrap();
    for id in ["future", "unknown", "zero"] {
        assert_eq!(last_use(&runtime, id), NOW, "{id}");
    }
    let days = UNUSED_DISK_MS;
    runtime
        .delete_unused_disks_at(NOW + days - 1, days - 1)
        .unwrap();
    assert_eq!(deletions(&fake), [""; 0]);
    runtime.delete_unused_disks_at(NOW + days, days).unwrap();
    runtime
        .delete_unused_disks_at(NOW + days + 10_000, days + 10_000)
        .unwrap();
    assert_eq!(deletions(&fake), ["future", "unknown", "zero"]);
}

#[test]
fn a_clock_that_was_set_back_starts_the_count_again() {
    let (runtime, fake, _storage) = fixture();
    insert_disk(&runtime, "disk", Some(NOW - DAY_MS));
    runtime.delete_unused_disks_at(NOW, 0).unwrap();
    let back = NOW - 100 * DAY_MS;
    runtime.delete_unused_disks_at(back, 10_000).unwrap();
    assert_eq!(last_use(&runtime, "disk"), back);
    // Setting it right again is a jump ahead.
    runtime.delete_unused_disks_at(NOW, 20_000).unwrap();
    assert_eq!(deletions(&fake), [""; 0]);
}

#[test]
fn a_disk_the_helper_cannot_delete_does_not_hold_up_the_others() {
    let (runtime, fake, _storage) = fixture();
    for (index, id) in ["a", "b", "c", "d"].into_iter().enumerate() {
        let used = NOW - UNUSED_DISK_MS - (10 - index as u64) * DAY_MS;
        insert_disk(&runtime, id, Some(used));
    }
    let hold = |id: &str| {
        let mut holders = fake.disk_holders.lock().unwrap();
        holders.insert(id.into(), JOB.into());
    };
    hold("a");
    hold("b");
    let logs = crate::test_logs::capture(|| runtime.delete_unused_disks_at(NOW, 0).unwrap());
    let kept = logs
        .iter()
        .filter(|line| line.contains("unused_workspace_disk_kept"))
        .count();
    assert_eq!(kept, 2, "{logs:?}");
    for passed in [10_000, 20_000] {
        runtime
            .delete_unused_disks_at(NOW + passed, passed)
            .unwrap();
    }
    assert_eq!(deletions(&fake), ["a", "b", "c", "d"]);
    fake.disk_holders.lock().unwrap().clear();
    runtime
        .delete_unused_disks_at(NOW + HOUR_MS, HOUR_MS)
        .unwrap();
    assert_eq!(deletions(&fake), ["a", "b", "c", "d", "a", "b"]);
    let host = runtime.host.lock().unwrap();
    let disks = &host.snapshot.per_job.disks;
    assert!(disks
        .values()
        .all(|disk| !disk.workspace_deletion_pending()));
}
