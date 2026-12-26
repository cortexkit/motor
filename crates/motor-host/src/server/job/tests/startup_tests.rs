use super::*;

fn managed() -> (Arc<Runtime>, Arc<Fake>, Arc<Storage>) {
    let (old, fake, storage) = fixture();
    let settings = old.host.lock().unwrap().settings.clone();
    drop(old);
    let (journal, snapshot) = crate::store::SqliteJournal::open(storage.root.path()).unwrap();
    let mut host = Host::new(settings, snapshot, Box::new(journal));
    host.enforce_storage();
    fake.capacity_available.store(true, Ordering::SeqCst);
    *fake.readiness.lock().unwrap() = Some(motor_vm_helper::images::Readiness {
        job_vms_configured: true,
        workspace_disk_max_bytes: Some(1024),
        published_generations: vec!["gen-1".into(), "gen-2".into()],
    });
    let runtime = Runtime::with_broker_and_image_generations(
        "host".into(),
        host,
        fake.clone(),
        "http://broker".into(),
        "http://keys".into(),
    );
    runtime
        .configure_job_resolvers(vec!["1.1.1.1".into()])
        .unwrap();
    runtime.probe_storage();
    (runtime, fake, storage)
}

#[test]
fn missing_readiness_support_refuses_startup() {
    let (runtime, fake, _storage) = managed();
    *fake.readiness.lock().unwrap() = None;
    assert_eq!(
        runtime.validate_job_startup().unwrap_err().to_string(),
        "helper does not support per-job readiness"
    );
}

#[test]
fn unconfigured_job_helper_refuses_startup() {
    let (runtime, fake, _storage) = managed();
    fake.readiness
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .job_vms_configured = false;
    assert_eq!(
        runtime.validate_job_startup().unwrap_err().to_string(),
        "helper job_vms is not configured"
    );
}

#[test]
fn no_active_generation_refuses_startup() {
    let (runtime, _fake, _storage) = managed();
    assert!(runtime
        .validate_job_startup()
        .unwrap_err()
        .to_string()
        .starts_with("no active job image generation;"));
}

#[test]
fn missing_helper_workspace_maximum_refuses_startup_and_offline_selection() {
    let (runtime, fake, _storage) = managed();
    fake.readiness
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .workspace_disk_max_bytes = None;
    assert_eq!(
        runtime.validate_job_startup().unwrap_err().to_string(),
        "helper workspace_disk_max_bytes is not configured"
    );
    assert_eq!(
        runtime
            .select_initial_job_images("gen-1", unix_ms())
            .unwrap_err()
            .to_string(),
        "helper workspace_disk_max_bytes is not configured"
    );
}

#[test]
fn small_helper_workspace_maximum_refuses_startup_and_offline_selection() {
    let (runtime, fake, _storage) = managed();
    fake.readiness
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .workspace_disk_max_bytes = Some(1023);
    assert_eq!(
        runtime.validate_job_startup().unwrap_err().to_string(),
        "helper workspace_disk_max_bytes is below host workspace_disk_cap_bytes"
    );
    assert_eq!(
        runtime
            .select_initial_job_images("gen-1", unix_ms())
            .unwrap_err()
            .to_string(),
        "helper workspace_disk_max_bytes is below host workspace_disk_cap_bytes"
    );
}

#[test]
fn unpublished_active_generation_refuses_startup() {
    let (runtime, fake, _storage) = managed();
    runtime
        .select_initial_job_images("gen-1", unix_ms())
        .unwrap();
    fake.readiness
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .published_generations
        .clear();
    assert_eq!(
        runtime.validate_job_startup().unwrap_err().to_string(),
        "active job image generation gen-1 is no longer published and verified by the helper"
    );
}

#[test]
fn empty_active_image_hello_refuses_before_expensive_helper_readiness() {
    let (runtime, fake, _) = managed();
    runtime
        .select_initial_job_images("gen-1", unix_ms())
        .unwrap();
    runtime
        .host
        .lock()
        .unwrap()
        .snapshot
        .per_job
        .images
        .get_mut("gen-1")
        .unwrap()
        .manifest
        .hello = json!({});
    fake.calls.lock().unwrap().clear();
    let error = runtime.validate_job_startup().unwrap_err();
    assert!(format!("{error:#}").contains("pinned Hello"));
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[test]
fn offline_selection_is_durable_fenced_and_cannot_replace_an_active_generation() {
    let (runtime, fake, storage) = managed();
    assert!(crate::store::SqliteJournal::open(storage.root.path()).is_err());
    let before = runtime.host.lock().unwrap().snapshot.clone();
    assert!(runtime
        .select_initial_job_images("unknown", unix_ms())
        .unwrap_err()
        .to_string()
        .contains("not published and verified"));
    assert_eq!(runtime.host.lock().unwrap().snapshot, before);
    runtime
        .select_initial_job_images("gen-1", unix_ms())
        .unwrap();
    runtime
        .select_initial_job_images("gen-1", unix_ms())
        .unwrap();
    assert!(runtime
        .select_initial_job_images("gen-2", unix_ms())
        .unwrap_err()
        .to_string()
        .contains("already exists"));
    assert_eq!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.as_str() == "publish:gen-1")
            .count(),
        1
    );
    drop(runtime);
    let (journal, snapshot) = crate::store::SqliteJournal::open(storage.root.path()).unwrap();
    assert!(snapshot.per_job.images["gen-1"].current);
    assert!(!snapshot.per_job.images.contains_key("gen-2"));
    drop(journal);
}

#[test]
fn running_host_publishes_a_new_generation_through_the_admin_socket() {
    let (runtime, fake, _storage) = managed();
    runtime
        .select_initial_job_images("gen-1", unix_ms())
        .unwrap();
    // Only exactly {op, generation} is accepted; nothing else rides along.
    for bad in [
        json!({"op":"publish_job_images"}),
        json!({"op":"publish_job_images","generation":"gen-2","extra":1}),
    ] {
        assert!(runtime.host_admin(&bad).is_err(), "{bad}");
    }
    let reply = runtime
        .host_admin(&json!({"op":"publish_job_images","generation":"gen-2"}))
        .unwrap();
    assert_eq!(reply, json!({"ok":true,"published":"gen-2"}));
    assert!(fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|call| call == "publish:gen-2"));
    assert!(runtime.host.lock().unwrap().snapshot.per_job.images["gen-2"].current);
}

#[test]
fn a_job_that_ends_during_a_publication_does_not_stop_the_tick() {
    let (runtime, fake, _storage) = managed();
    runtime
        .select_initial_job_images("gen-1", unix_ms())
        .unwrap();
    runtime.prepare_job_startup().unwrap();
    runtime.recover().unwrap();
    runtime.tick(unix_ms()).unwrap();
    claim(&runtime, &claims(JOB));
    *fake.hang.lock().unwrap() = "publish";
    let publisher = runtime.clone();
    let publication =
        std::thread::spawn(move || publisher.publish_job_images("gen-2", unix_ms()).unwrap());
    let deadline = std::time::Instant::now() + STUCK;
    while !fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|call| call == "publish:gen-2")
    {
        assert!(std::time::Instant::now() < deadline, "publication stuck");
        std::thread::yield_now();
    }
    let ending = runtime.clone();
    let (sent, ticked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        ending.stop_job(JOB, true, false).unwrap();
        ending.tick(unix_ms()).unwrap();
        let _ = sent.send(());
    });
    let ticked = ticked.recv_timeout(STUCK);
    *fake.gate.0.lock().unwrap() = true;
    fake.gate.1.notify_all();
    publication.join().unwrap();
    ticked.expect("the tick waits for the publication");
    assert!(runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].ended);
}

#[test]
fn the_tick_deletes_an_unused_image_although_no_job_ends() {
    let (runtime, fake, _storage) = managed();
    runtime
        .select_initial_job_images("gen-1", unix_ms())
        .unwrap();
    fake.fail_image_removal.store(true, Ordering::SeqCst);
    assert!(runtime.publish_job_images("gen-2", unix_ms()).is_err());
    let removed = || {
        let host = runtime.host.lock().unwrap();
        let images = &host.snapshot.per_job.images;
        assert!(images["gen-2"].current);
        images["gen-1"].removed
    };
    assert!(!removed());
    fake.fail_image_removal.store(false, Ordering::SeqCst);
    runtime.tick(unix_ms()).unwrap();
    assert!(removed());
}

fn image_calls(fake: &Fake, kind: &str) -> Vec<String> {
    let calls = fake.calls.lock().unwrap();
    calls
        .iter()
        .filter_map(|call| call.strip_prefix(kind)?.strip_prefix(':'))
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_previous_image_can_be_published_again_until_a_third_one_replaces_it() {
    let (runtime, fake, _storage) = managed();
    runtime
        .select_initial_job_images("gen-1", unix_ms())
        .unwrap();
    let current = || {
        let host = runtime.host.lock().unwrap();
        let images = &host.snapshot.per_job.images;
        assert_eq!(images.values().filter(|image| image.current).count(), 1);
        let (id, _) = images.iter().find(|(_, image)| image.current).unwrap();
        id.clone()
    };
    let removed = |id: &str| {
        let host = runtime.host.lock().unwrap();
        host.snapshot.per_job.images[id].removed
    };
    // No job holds the replaced image, so its published files go at once.
    runtime.publish_job_images("gen-2", unix_ms()).unwrap();
    assert!(removed("gen-1"));
    assert_eq!(image_calls(&fake, "originals"), [""; 0]);

    // Another content under the same name is no way back.
    fake.changed_images.lock().unwrap().insert("gen-1".into());
    let before = runtime.host.lock().unwrap().snapshot.clone();
    let error = runtime.publish_job_images("gen-1", unix_ms()).unwrap_err();
    assert!(error.to_string().contains("another content"), "{error}");
    assert!(runtime.host.lock().unwrap().snapshot == before);
    fake.changed_images.lock().unwrap().clear();

    runtime.publish_job_images("gen-1", unix_ms()).unwrap();
    assert_eq!(current(), "gen-1");
    assert!(!removed("gen-1"));
    assert!(removed("gen-2"));
    assert_eq!(image_calls(&fake, "originals"), [""; 0]);

    runtime.publish_job_images("gen-3", unix_ms()).unwrap();
    assert_eq!(current(), "gen-3");
    assert_eq!(image_calls(&fake, "originals"), ["gen-2"]);

    // Without its staged files an image can't come back. The current one stays,
    // and the name stays bound to its content.
    assert!(runtime.publish_job_images("gen-2", unix_ms()).is_err());
    assert_eq!(current(), "gen-3");
    assert!(removed("gen-2"));
    runtime.publish_job_images("gen-1", unix_ms()).unwrap();
    assert_eq!(current(), "gen-1");
}

#[test]
fn going_back_to_an_image_that_jobs_still_use_leaves_it_to_them() {
    let (runtime, fake, _storage) = managed();
    runtime
        .select_initial_job_images("gen-1", unix_ms())
        .unwrap();
    runtime.prepare_job_startup().unwrap();
    runtime.recover().unwrap();
    runtime.tick(unix_ms()).unwrap();
    claim(&runtime, &claims(JOB));
    let execution = runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].clone();
    runtime.job_resources.prepare(&execution).unwrap();
    runtime.publish_job_images("gen-2", unix_ms()).unwrap();
    // This account came after the first image had been replaced.
    let mut newcomer = claims(JOB2);
    newcomer.sub = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAW".into();
    claim(&runtime, &newcomer);

    fake.fail_image_prepare.store(true, Ordering::SeqCst);
    assert!(runtime.publish_job_images("gen-1", unix_ms()).is_err());
    assert_eq!(image_calls(&fake, "remove"), [""; 0]);
    assert!(runtime.host.lock().unwrap().snapshot.per_job.images["gen-2"].current);
    runtime.job_resources.acquire(&execution).unwrap();

    fake.fail_image_prepare.store(false, Ordering::SeqCst);
    runtime.publish_job_images("gen-1", unix_ms()).unwrap();
    assert_eq!(image_calls(&fake, "remove"), [""; 0]);
    runtime.job_resources.acquire(&execution).unwrap();
    let host = runtime.host.lock().unwrap();
    let image = &host.snapshot.per_job.images["gen-1"];
    assert!(image.current);
    assert_eq!(image.accounts.values().collect::<Vec<_>>(), [&true, &true]);
}

#[test]
fn the_originals_of_an_image_go_with_the_second_publication_after_it() {
    for old_helper in [false, true] {
        let (runtime, fake, _storage) = managed();
        fake.old_helper.store(old_helper, Ordering::SeqCst);
        runtime
            .select_initial_job_images("gen-1", unix_ms())
            .unwrap();
        runtime.prepare_job_startup().unwrap();
        runtime.recover().unwrap();
        runtime.tick(unix_ms()).unwrap();
        // This job's checkout disk makes its account known to the host.
        claim(&runtime, &claims(JOB));
        fake.calls.lock().unwrap().clear();
        runtime.publish_job_images("gen-2", unix_ms()).unwrap();
        assert_eq!(
            *fake.calls.lock().unwrap(),
            ["publish:gen-2", "prepare:gen-2"]
        );
        fake.calls.lock().unwrap().clear();
        runtime.publish_job_images("gen-3", unix_ms()).unwrap();
        assert_eq!(
            *fake.calls.lock().unwrap(),
            [
                "publish:gen-3",
                "prepare:gen-3",
                "originals:gen-1",
                "remove:gen-2"
            ]
        );
    }
}

#[test]
fn a_new_accounts_first_job_waits_while_the_staged_files_of_its_image_go() {
    let (runtime, fake, _storage) = managed();
    runtime
        .select_initial_job_images("gen-1", unix_ms())
        .unwrap();
    runtime.prepare_job_startup().unwrap();
    runtime.recover().unwrap();
    runtime.tick(unix_ms()).unwrap();
    // This job keeps the image it was admitted with, and its account's copy of
    // it is still to be made after two more publications.
    claim(&runtime, &claims(JOB));
    runtime.publish_job_images("gen-2", unix_ms()).unwrap();
    *fake.hang.lock().unwrap() = "originals";
    let publishing = runtime.clone();
    let publication = std::thread::spawn(move || {
        publishing.publish_job_images("gen-3", unix_ms()).unwrap();
    });
    let deadline = std::time::Instant::now() + STUCK;
    while !fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|call| call == "originals:gen-1")
    {
        assert!(std::time::Instant::now() < deadline, "publication stuck");
        std::thread::yield_now();
    }
    // The helper holds the image's lock now.
    let execution = runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].clone();
    let preparing = runtime.clone();
    let (sent, prepared) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(preparing.job_resources.prepare(&execution));
    });
    // A job that did not wait has its answer by now: the helper's refusal.
    let early = prepared.recv_timeout(Duration::from_millis(500));
    *fake.gate.0.lock().unwrap() = true;
    fake.gate.1.notify_all();
    publication.join().unwrap();
    early
        .or_else(|_| prepared.recv_timeout(STUCK))
        .expect("the job never got its copy")
        .expect("the helper refused the job's copy");
    let host = runtime.host.lock().unwrap();
    assert!(host.snapshot.per_job.images["gen-1"].accounts[&claims(JOB).sub]);
}

#[tokio::test]
async fn image_managed_runtime_starts_and_serves_a_job() {
    let (runtime, fake, _storage) = managed();
    runtime
        .select_initial_job_images("gen-1", unix_ms())
        .unwrap();
    runtime.prepare_job_startup().unwrap();
    runtime.recover().unwrap();
    runtime.tick(unix_ms()).unwrap();
    let c = claims(JOB);
    let id = claim(&runtime, &c);
    let (mut client, task) = start(runtime.clone(), c, id).await;
    queued(&mut client, JOB).await;
    next_type(&mut client, "output").await;
    {
        let host = runtime.host.lock().unwrap();
        assert!(host.snapshot.leases[JOB].delivered);
        assert_eq!(
            host.snapshot.per_job.executions[JOB]
                .image_generation
                .as_deref(),
            Some("gen-1")
        );
    }
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .filter(|call| *call == &format!("start:{JOB}"))
            .count(),
        1
    );
    assert!(calls.contains(&"prepare:gen-1".to_owned()));
    drop(client);
    task.await.unwrap().unwrap();
    runtime.stop_job(JOB, true, false).unwrap();
}

#[test]
fn startup_and_status_of_a_machine_with_its_own_runner_cause_no_helper_traffic() {
    let (runtime, fake, _storage) = fixture();
    runtime.host.lock().unwrap().settings =
        crate::config::HostSettings::LocalRunner(crate::config::LocalRunnerSettings {
            platform: crate::config::LocalPlatform::MacosArm64,
            accounts: Vec::new(),
            job_channel: "jobs".into(),
            event_channel: "events".into(),
            admin_channel: "admin".into(),
            report_reservation: false,
        });
    let before = runtime.host.lock().unwrap().snapshot.clone();
    runtime.prepare_job_startup().unwrap();
    let status = runtime.host_admin(&json!({"op":"host_status"})).unwrap();
    assert_eq!(serde_json::to_vec(&status).unwrap(), br#"{"accept_until_ms":null,"active_leases":0,"bounded_drain_cancelled":false,"bounded_drain_started":false,"broker_draining":false,"broker_heartbeat_at_ms":null,"draining":false,"no_op":null,"ok":true,"set_at_ms":null}"#);
    assert_eq!(runtime.host.lock().unwrap().snapshot, before);
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[test]
fn per_job_status_exposes_background_work_and_counts_pending_execution_teardown() {
    let (runtime, _fake, _storage) = fixture();
    claim(&runtime, &claims(JOB));
    // Lease closure precedes proof that its VM released the disk.
    runtime
        .host
        .lock()
        .unwrap()
        .snapshot
        .leases
        .get_mut(JOB)
        .unwrap()
        .state = crate::state::LeaseState::Ended;
    let status = runtime.host_admin(&json!({"op":"host_status"})).unwrap();
    assert_eq!(status["active_leases"], 0);
    assert_eq!(status["active_job_vms"], 1);
    assert!(status.get("active_fills").is_none());
    assert_eq!(status["active_recoveries"], 0);
    let drain = runtime.host_admin(&json!({"op":"drain_host"})).unwrap();
    for field in ["active_job_vms", "active_fills", "active_recoveries"] {
        assert!(drain.get(field).is_none());
    }
}
