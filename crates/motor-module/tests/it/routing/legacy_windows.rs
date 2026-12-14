use super::*;

#[tokio::test]
async fn retired_direct_windows_rows_load_without_the_endpoint_and_cannot_reconnect() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    fs::create_dir_all(&peer.module_state).unwrap();
    let [committed, unsent, saved_request, accepted] = [(); 4].map(|()| Uuid::now_v7());
    let mut acceptance = Accepted::new(accepted, 0);
    acceptance.platform = Some(Platform::Windows);
    let mut jobs = serde_json::Map::new();
    for (id, evidence) in [
        (committed, json!({"direct_run_committed": true})),
        (unsent, json!({"direct_run_committed": false})),
        (
            saved_request,
            json!({"resume": {"request": {"platform": "windows"}}}),
        ),
        (
            accepted,
            json!({"submission": {"principal": "fixture", "key": "legacy", "digest": "old",
            "accepted": acceptance}}),
        ),
    ] {
        let mut job = json!({
            "queue_wait_limit_s": 900,
            "pending_cancel": false,
            "local_terminal": null,
            "runner_instance": f.config.runner_instance,
            "windows_runner": {"host":"retired.example.invalid", "instance":f.config.runner_instance}
        });
        job.as_object_mut()
            .unwrap()
            .extend(evidence.as_object().unwrap().clone());
        jobs.insert(id.to_string(), job);
    }
    fs::write(
        peer.module_state.join("state.json"),
        serde_json::to_vec(&json!({"jobs": jobs, "snapshots": {}})).unwrap(),
    )
    .unwrap();

    {
        let storage = crate::storage::Storage::open(&peer.module_state).unwrap();
        for id in [committed, unsent, saved_request, accepted] {
            let record = storage.job(id).expect("legacy job must load");
            assert_eq!(
                record.runner_instance.as_deref(),
                Some(f.config.runner_instance.as_str())
            );
            let value = serde_json::to_value(record).unwrap();
            assert!(value.get("windows_runner").is_none());
        }
    }

    let motor = peer.motor(f.config.clone());
    motor.resume_finishes().await;
    for id in [committed, unsent, saved_request, accepted] {
        let attach = motor.attach(AttachRequest::new(id, 0)).err().unwrap();
        let status = motor.job_status(id).await.unwrap_err();
        let cancel = motor.cancel(CancelRequest::new(id)).await.unwrap_err();
        for error in [attach, status, cancel] {
            assert!(
                error.to_string().contains("retired direct Windows route"),
                "{error}"
            );
        }
    }
    motor.close().await;
    assert!(peer.visits.lock().unwrap().is_empty());
}
