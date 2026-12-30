use super::*;
use crate::storage::{Storage, FORMAT_VERSION};
use std::{collections::BTreeMap, fs, path::Path};

const AFT: u16 = 7;
const DIRECT: u16 = 8;

impl Daemon {
    fn store(&self) -> PathBuf {
        self.scratch.join("cortexkit/motor/store.db.ck-motor")
    }

    async fn storage_test(managed: bool, late_handle: bool) -> (Self, Arc<tokio::sync::Semaphore>) {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut daemon = Self::start_mode(managed, managed, |mut config| {
            config.admit_direct_exec = true;
            Handler::new(config)
                .with_storage_gate(Arc::clone(&gate))
                .with_storage_ready_deadline(Duration::from_secs(1))
        })
        .await;
        if !late_handle {
            daemon.install_handle();
        }
        if managed {
            let (corr, _) = daemon.request("config.declare").await;
            daemon.reply(corr, json!({"op":"config.declare"})).await;
            daemon.deliver(json!({"admit_direct_exec":true}), 0).await;
            let (corr, _) = daemon.request("catalog.update").await;
            daemon.reply(corr, json!({"op":"catalog.update"})).await;
        }
        (daemon, gate)
    }

    async fn bind_for_storage_test(&mut self, channel: u16) -> Frame {
        let principal = if channel == DIRECT {
            json!({"kind":"direct"})
        } else {
            json!({"kind":"reserved", "module_id":"aft"})
        };
        send(
            &mut self.wire,
            FrameType::Request,
            800,
            json!({
                "op":"route.bind", "route_channel":channel, "epoch":1,
                "target":{"kind":"management_surface", "module_id":"motor"},
                "identity":{"harness":"storage-test", "session":"s"},
                "principal":principal, "scope":null
            }),
        )
        .await;
        self.next().await
    }

    async fn ready_request(&mut self) -> u64 {
        let (corr, ready) = self.request("catalog.update").await;
        assert_eq!(ready["ready"], true);
        corr
    }

    async fn call_storage(&mut self, channel: u16, op: &str, params: Value) -> Frame {
        send_on(
            &mut self.wire,
            FrameType::Request,
            channel,
            900,
            json!({"op":op, "params":params}),
        )
        .await;
        self.next().await
    }

    async fn await_open_attempts(&self, count: usize) {
        timeout(DEADLINE, async {
            while self.handler.storage_open_attempts.load(Ordering::Relaxed) < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("storage open attempt did not finish");
    }
}

fn store_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            files.extend(
                store_bytes(&entry.path())
                    .into_iter()
                    .map(|(path, bytes)| (PathBuf::from(entry.file_name()).join(path), bytes)),
            );
        } else {
            files.insert(entry.file_name().into(), fs::read(entry.path()).unwrap());
        }
    }
    files
}

fn spoil_store(root: &Path, damage: StoreDamage) {
    drop(Storage::open(root).unwrap());
    let checkpoint = root.join("state.json");
    let segment = || {
        fs::read_dir(root)
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.file_name().to_string_lossy().starts_with("journal-"))
            .unwrap()
            .path()
    };
    match damage {
        StoreDamage::CheckpointNotJson => {
            let mut state: Value = serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
            state["jobs"] = json!(false);
            fs::write(checkpoint, state.to_string()).unwrap();
            // Even the torn tail must stay intact if the checkpoint isn't usable.
            fs::write(segment(), b"incomplete frame").unwrap();
        }
        StoreDamage::NewerFormat(version) => {
            let mut state: Value = serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
            state["_journal"]["version"] = json!(version);
            fs::write(checkpoint, state.to_string()).unwrap();
        }
        StoreDamage::JournalCorrupt => {
            // The bad frame is not last: startup may only trim a torn final frame.
            fs::write(segment(), b"bad frame\nnext frame\n").unwrap();
        }
    }
}

fn assert_refusal(frame: Frame, code: &str, message: &str) {
    assert_eq!(frame.header.ty, FrameType::Error);
    let error: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(error["code"], code);
    assert_eq!(error["message"], message);
}

async fn permanent_damage(damage: StoreDamage, code: &str, cause: &str, message: &str) {
    for managed in [false, true] {
        let (mut daemon, gate) = Daemon::storage_test(managed, !managed).await;
        let store = daemon.store();
        spoil_store(&store, damage);
        let before = store_bytes(&store);
        let findings = crate::doctor::check(&daemon.scratch, |_| Ok(u64::MAX)).unwrap();
        let [finding] = findings.as_slice() else {
            panic!("expected one doctor finding: {findings:?}")
        };
        let finding = serde_json::to_value(finding).unwrap();
        assert_eq!(finding["causes"][0]["code"], cause);

        // Admission before an open is possible without managed settings.
        // Those routes must get a refusal, not an assertion about an old job.
        if !managed {
            for channel in [AFT, DIRECT] {
                assert_eq!(
                    daemon.bind_for_storage_test(channel).await.header.ty,
                    FrameType::Response
                );
            }
        }
        gate.add_permits(1);
        if !managed {
            // Registration may hand us the handle after the background open.
            daemon.await_open_attempts(1).await;
            assert!(daemon.handler.ready().await.is_err());
            daemon.install_handle();
        }
        let corr = daemon.ready_request().await;
        let health = daemon.handler.health_answer().await;
        assert!(matches!(health.report().status, HealthStatus::Failing));
        assert_eq!(
            health.report().summary.as_deref(),
            Some(message.trim_end_matches('.'))
        );
        assert_eq!(
            serde_json::to_value(health).unwrap()["causes"],
            finding["causes"]
        );
        daemon.reply(corr, json!({"op":"catalog.update"})).await;
        assert_refusal(daemon.bind_for_storage_test(9).await, code, message);

        if !managed {
            for channel in [AFT, DIRECT] {
                let refused = daemon.call_storage(channel, "exec.run", json!({})).await;
                assert_eq!(refused.header.ty, FrameType::StreamData);
                let wire: Value = serde_json::from_slice(&refused.body).unwrap();
                assert_eq!(wire["ran"], "none");
                let StreamRecord::Terminal(terminal) = serde_json::from_value(wire).unwrap() else {
                    panic!("storage refusal was not a terminal record");
                };
                assert_eq!(
                    terminal.outcome,
                    Outcome::RefusedBeforeStart {
                        reason: RefusalReason::Unknown(code.into())
                    }
                );
                assert_eq!(terminal.refusal_detail.as_deref(), Some(message));
                assert_eq!(terminal.retry_after_ms, None);
                assert_eq!(daemon.next().await.header.ty, FrameType::StreamEnd);
                for op in ["exec.attach", "exec.status", "exec.cancel"] {
                    let frame = daemon
                        .call_storage(channel, op, json!({"job_id": Uuid::now_v7()}))
                        .await;
                    assert_refusal(frame, code, message);
                }
            }
        }

        assert!(
            timeout(Duration::from_millis(150), read_frame(&mut daemon.wire))
                .await
                .is_err(),
            "readiness was sent again"
        );
        assert_eq!(
            daemon.handler.storage_open_attempts.load(Ordering::Relaxed),
            1
        );
        assert_eq!(store_bytes(&store), before);
        daemon.handler.shutdown().await;
        assert_eq!(store_bytes(&store), before);
        daemon.finish().await;
    }
}

#[tokio::test]
async fn corrupt_interior_frame_reports_damage_without_changing_the_store() {
    permanent_damage(
        StoreDamage::JournalCorrupt,
        "store_damaged",
        "job_store_unreadable",
        "The build history is damaged, so no build can start. Keep the file and run `ck doctor`.",
    )
    .await;
}

#[tokio::test]
async fn unreadable_checkpoint_reports_damage_without_changing_the_store() {
    permanent_damage(
        StoreDamage::CheckpointNotJson,
        "store_damaged",
        "job_store_unreadable",
        "The build history is damaged, so no build can start. Keep the file and run `ck doctor`.",
    )
    .await;
}

#[tokio::test]
async fn newer_format_reports_update_without_changing_the_store() {
    permanent_damage(
        StoreDamage::NewerFormat(FORMAT_VERSION + 1),
        "store_newer",
        "job_store_newer",
        "A newer version of Remote Builds wrote the build history. Update Remote Builds.",
    )
    .await;
}

#[tokio::test]
async fn failed_readiness_advertisement_is_retried_without_reopening_damaged_storage() {
    let (mut daemon, gate) = Daemon::storage_test(true, false).await;
    spoil_store(&daemon.store(), StoreDamage::CheckpointNotJson);
    gate.add_permits(1);
    let corr = daemon.ready_request().await;
    send(
        &mut daemon.wire,
        FrameType::Error,
        corr,
        json!({"code":"internal_error", "message":"try again"}),
    )
    .await;
    let corr = daemon.ready_request().await;
    daemon.reply(corr, json!({"op":"catalog.update"})).await;
    assert_eq!(
        daemon.handler.storage_open_attempts.load(Ordering::Relaxed),
        1
    );
    daemon.finish().await;
}

async fn lost_readiness_reply(damaged: bool) {
    let (mut daemon, gate) = Daemon::storage_test(true, false).await;
    if damaged {
        spoil_store(&daemon.store(), StoreDamage::CheckpointNotJson);
    }
    gate.add_permits(1);
    daemon.ready_request().await;
    // Let the SDK's reply deadline pass, but don't answer the request. The SDK
    // now needs a full catalog update before it can send another readiness change.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    let (corr, refreshed) = daemon.request("catalog.update").await;
    assert_eq!(refreshed["provides"], json!(manifest("motor").provides));
    assert_eq!(
        refreshed["capabilities"],
        json!(capabilities(Some(&daemon.handler.current_config())))
    );
    assert!(refreshed["ready"].is_null());
    daemon.reply(corr, json!({"op":"catalog.update"})).await;
    let corr = daemon.ready_request().await;
    daemon.reply(corr, json!({"op":"catalog.update"})).await;
    assert_eq!(
        daemon.handler.storage_open_attempts.load(Ordering::Relaxed),
        1
    );
    daemon.finish().await;
}

#[tokio::test]
async fn lost_readiness_reply_refreshes_the_catalog_for_an_open_store() {
    lost_readiness_reply(false).await;
}

#[tokio::test]
async fn lost_readiness_reply_refreshes_the_catalog_for_a_damaged_store() {
    lost_readiness_reply(true).await;
}

#[tokio::test]
async fn startup_serves_after_two_retryable_open_failures_clear() {
    let (mut daemon, gate) = Daemon::storage_test(true, false).await;
    let store = daemon.store();
    fs::write(&store, b"blocks creation of the storage directory").unwrap();
    assert!(crate::doctor::check(&daemon.scratch, |_| Ok(u64::MAX)).is_err());
    for attempt in 1..=2 {
        gate.add_permits(1);
        daemon.await_open_attempts(attempt).await;
        assert_eq!(
            *daemon.handler.storage_state.borrow(),
            StorageState::Opening
        );
    }
    fs::remove_file(store).unwrap();
    gate.add_permits(1);
    let corr = daemon.ready_request().await;
    daemon.reply(corr, json!({"op":"catalog.update"})).await;
    assert_eq!(
        daemon.handler.storage_open_attempts.load(Ordering::Relaxed),
        3
    );
    assert!(crate::doctor::check(&daemon.scratch, |_| Ok(u64::MAX))
        .unwrap()
        .is_empty());
    assert_eq!(
        daemon.bind_for_storage_test(AFT).await.header.ty,
        FrameType::Response
    );
    assert_eq!(
        daemon
            .call_storage(AFT, "exec.status", json!({}))
            .await
            .header
            .ty,
        FrameType::Response
    );
    daemon.finish().await;
}

#[tokio::test]
async fn lasting_open_error_leaves_storage_opening_and_requests_time_out() {
    let (mut daemon, gate) = Daemon::storage_test(false, false).await;
    fs::write(daemon.store(), b"blocks creation of the storage directory").unwrap();
    assert_eq!(
        daemon.bind_for_storage_test(AFT).await.header.ty,
        FrameType::Response
    );
    assert!(crate::doctor::check(&daemon.scratch, |_| Ok(u64::MAX)).is_err());
    for attempt in 1..=3 {
        gate.add_permits(1);
        daemon.await_open_attempts(attempt).await;
        assert_eq!(
            *daemon.handler.storage_state.borrow(),
            StorageState::Opening
        );
    }
    let health = daemon.handler.health().await;
    assert!(health.detail.unwrap().contains("storage_open_failed"));
    let refusal = daemon.call_storage(AFT, "exec.status", json!({})).await;
    assert_eq!(refusal.header.ty, FrameType::Error);
    let error: Value = serde_json::from_slice(&refusal.body).unwrap();
    assert_eq!(error["code"], "motor_unavailable");
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("storage still opening after 1000 ms"));
    assert_eq!(
        *daemon.handler.storage_state.borrow(),
        StorageState::Opening
    );
    daemon.finish().await;
}
