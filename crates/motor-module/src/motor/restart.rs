use super::*;
use tokio::time::Instant;

pub(super) const NOTICE: &str = "resuming after a Remote Builds restart";

#[derive(Debug)]
pub(super) struct InterruptedUpload(pub TerminalRecord);

impl std::fmt::Display for InterruptedUpload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("host confirmed an interrupted upload before the command started")
    }
}

impl std::error::Error for InterruptedUpload {}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct ResumeData<R = RunRequest, O = crate::ReturnOptions, C = String> {
    pub request: R,
    pub returns: O,
    pub caller: C,
    pub submitted_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<snapshot::SnapshotCapture>,
}

pub(super) struct Restored {
    pub snapshots: Snapshots,
    pub placement: PlacementBudget,
}

#[derive(Clone, Copy)]
pub(super) struct PlacementBudget {
    pub deadline: Instant,
    pub probe: bool,
}

pub(super) fn notice(id: Uuid) -> StreamRecord {
    StreamRecord::Progress(
        Progress::new(ProgressPhase::PlacementWait, 0, Some(NOTICE.into()))
            .expect("restart progress detail is valid")
            .with_job_id(id),
    )
}

impl Motor {
    fn restart_submission(&self, id: Uuid) -> Option<Submission> {
        let mut active = self.submissions.lock().unwrap();
        if active.contains_key(&id) {
            return None;
        }
        active.insert(
            id,
            SubmissionSignals {
                ready: watch::channel(()).0,
                windows_placement: None,
                restarting: true,
            },
        );
        Some(Submission {
            motor: self.clone(),
            id,
        })
    }

    pub(super) fn restarting(&self, id: Uuid) -> bool {
        self.submissions
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|s| s.restarting)
    }

    pub(super) fn restart_direct_placement(&self) {
        for (id, job) in self.storage.health_jobs() {
            if !job.direct_awaiting_placement() || job.build_server_job_id.is_some() {
                continue;
            }
            let Some(submission) = self.restart_submission(id) else {
                continue;
            };
            // Serialize cancellation with sending Run on both direct platforms,
            // even when placement has only one runner to choose from.
            self.submissions
                .lock()
                .unwrap()
                .get_mut(&id)
                .unwrap()
                .windows_placement = Some(Arc::new(WindowsPlacement::new()));
            let motor = self.clone();
            let mut shutdown = self.hosted_cleanup.shutdown.subscribe();
            let (tx, mut records) = mpsc::channel(32);
            let (_signal, wake) = watch::channel(false);
            tokio::spawn(async move {
                let _submission = submission;
                // The caller can reattach independently once placement is done.
                // Drain the producer even before any caller has reattached.
                let drain = async { while records.recv().await.is_some() {} };
                let run = async {
                    if let Err(error) = motor.run_restarted(id, &tx, wake).await {
                        tracing::warn!(job_id = %id, %error, "could not recover direct placement");
                    }
                    drop(tx);
                };
                tokio::select! {
                    _ = shutdown.wait_for(|stopping| *stopping) => {},
                    _ = async { tokio::join!(drain, run); } => {},
                }
            });
        }
    }

    pub(super) fn direct_restart_notice(&self, id: Uuid) -> bool {
        self.restarting(id)
            && self
                .storage
                .job(id)
                .and_then(|job| job.resume)
                .and_then(|mut data| data.get_mut("request").map(serde_json::Value::take))
                .and_then(|request| serde_json::from_value::<RunRequest>(request).ok())
                .is_some_and(|request| request.progress())
    }

    pub(super) fn restart_hosted_placement(&self) {
        for (id, job) in self.storage.health_jobs() {
            // Legacy jobs without saved data can use the existing release and
            // retirement path. No placement task could recover their request.
            if job.resume.is_none() && !job.pending_cancel {
                continue;
            }
            if !job.hosted_route().is_some_and(|route| {
                route.run_delivery == crate::hosted::RunDelivery::RecoveredUnsent
                    || job.interrupted_upload()
            }) {
                continue;
            }
            let Some(submission) = self.restart_submission(id) else {
                continue;
            };
            let owner = self.reserve_hosted_result(id, 0);
            let (tx, records) = mpsc::channel(32);
            let wake = owner.wake.subscribe();
            let motor = self.clone();
            let steps = tx.clone();
            let producer = tokio::spawn(async move {
                let _submission = submission;
                if let Err(error) = motor.run_restarted(id, &steps, wake).await {
                    let _ = steps.send(Err(error)).await;
                }
            });
            self.collect_hosted_result(id, owner, tx, records, producer);
        }
    }

    pub(super) async fn restart_interrupted_upload(
        &self,
        id: Uuid,
        terminal: &TerminalRecord,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let _submission = self
            .restart_submission(id)
            .ok_or_else(|| io::Error::other("upload recovery already owns this job"))?;
        self.storage.save_interrupted_upload(id)?;
        if self.storage.job(id).is_some_and(|job| job.resume.is_none()) {
            let mut cause = "ck-motor restarted before this job's upload finished; the command never started; the saved run request is missing".to_owned();
            if let Some(detail) = &terminal.refusal_detail {
                cause.push_str(": ");
                cause.push_str(detail);
            }
            return self.restart_refusal(id, &cause, tx).await;
        }
        let owner = self.hosted_results.lock().unwrap().get(&id).cloned();
        if let Some(owner) = owner {
            owner.restart_upload();
        }
        self.run_restarted(id, tx, wake).await
    }

    pub(super) async fn restart_refusal(
        &self,
        id: Uuid,
        cause: &str,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<()> {
        let terminal = self.storage.settle_restart(id, cause)?;
        emit(tx, StreamRecord::Terminal(terminal)).await
    }

    async fn run_restarted(
        &self,
        id: Uuid,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let job = self.storage.job(id).expect("recovered job is retained");
        if job.pending_cancel {
            return self
                .restart_refusal(id, "cancelled before restart recovery", tx)
                .await;
        }
        let hosted = job.hosted_route();
        let data = match job.resume.as_ref() {
            None => {
                return self
                    .restart_refusal(id, "the saved run request is missing", tx)
                    .await
            }
            Some(data) => serde_json::from_value::<ResumeData>(data.clone()),
        };
        let Ok(ResumeData {
            request,
            returns,
            caller,
            submitted_at_ms,
            capture,
        }) = data
        else {
            return self
                .restart_refusal(id, "the saved run request is unreadable", tx)
                .await;
        };
        let remaining = job
            .queue_wait_limit_s
            .saturating_mul(1000)
            .saturating_sub(crate::storage::now_ms().saturating_sub(submitted_at_ms));
        // A checkout wait does not spend the queue budget, but its duration is
        // not saved. Ask the broker before expiring an unsent hosted job.
        let probe = remaining == 0 && hosted.as_ref().is_some_and(|route| !route.run_sent());
        let Some(deadline) = Instant::now()
            .checked_add(Duration::from_millis(remaining))
            .filter(|_| remaining != 0 || probe)
        else {
            return self
                .restart_refusal(id, "the original queue-wait budget expired", tx)
                .await;
        };
        let Some(capture) = capture else {
            return self
                .restart_refusal(id, "the saved snapshot is missing", tx)
                .await;
        };
        if request.progress() {
            emit(tx, notice(id)).await?;
        }
        let parent = self.spool_root.clone();
        let cache = self.git_dependency_cache.clone();
        let network = request.network == Some(Network::Outbound);
        let snapshots = tokio::task::spawn_blocking(move || {
            capture
                .reopen(&parent, id)?
                .with_fetched_git_dependencies(&cache, network)
                .map_err(|error| io::Error::other(error.check))
        })
        .await
        .map_err(io::Error::other)?;
        let snapshots = match snapshots {
            Ok(snapshots) => snapshots,
            Err(error) => {
                let detail = snapshot_refusal_detail(
                    error.to_string(),
                    &self.spool_root,
                    request.env.values().cloned(),
                );
                return self.restart_refusal(id, &detail, tx).await;
            }
        };
        if self.pending(id) || (!probe && Instant::now() >= deadline) {
            return self
                .restart_refusal(id, "the original queue-wait budget expired", tx)
                .await;
        }
        if let Some(state) = hosted {
            let client = self.hosted_client(state);
            let cleanup_deadline = if probe {
                Instant::now() + crate::hosted::BROKER_TRANSPORT_BUDGET
            } else {
                deadline
            };
            match tokio::time::timeout_at(
                cleanup_deadline,
                client.rebook_after_restart(id, &self.storage),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(crate::hosted::Error::Shutdown)) => return Ok(()),
                Ok(Err(error)) => {
                    self.log_hosted_failure(id, "restart_rebook", error.code());
                    return self
                        .restart_refusal(id, "could not retire the previous hosted booking", tx)
                        .await;
                }
                Err(_) => {
                    return self
                        .restart_refusal(id, "the original queue-wait budget expired", tx)
                        .await
                }
            }
        } else {
            let platform = request.platform.as_ref();
            let target = match self.config.target(platform) {
                Ok(target) if matches!(platform, Some(Platform::Windows | Platform::Macos)) => {
                    target
                }
                _ => {
                    return self
                        .restart_refusal(id, "the direct runner is no longer configured", tx)
                        .await
                }
            };
            let windows = (platform == Some(&Platform::Windows))
                .then(|| self.config.windows_runners.first().cloned())
                .flatten();
            self.storage
                .reset_direct_placement(id, target.instance, windows)?;
        }
        Box::pin(self.run_job_for_caller(
            id,
            (request, returns, caller),
            Vec::new(),
            (
                remaining.div_ceil(1000),
                Some(Restored {
                    snapshots,
                    placement: PlacementBudget { deadline, probe },
                }),
            ),
            tx,
            wake,
        ))
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted::{
        boat_tests::{committed_repo, records, Boat},
        tests::harness::{Behavior, Harness, NoSsh},
    };
    use crate::hosted_salt::tests::motor as test_motor;
    use crate::motor::pinned_routing_tests::{
        lease_bodies, terminal_without_more_time, until, HeldClock,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn save_capture(motor: &Motor, id: Uuid, repo: &Path, submitted_at_ms: u64) -> String {
        save_request(
            motor,
            id,
            Harness::request(repo).with_progress(true),
            submitted_at_ms,
        )
    }

    fn save_request(motor: &Motor, id: Uuid, request: RunRequest, submitted_at_ms: u64) -> String {
        let snapshots = Snapshots::build(
            &motor.config,
            &request.workspace_key,
            &request.repository_root,
            &[],
            &motor.spool_root,
            id,
            None,
            &motor.storage,
        )
        .unwrap();
        motor
            .storage
            .save_resume(
                id,
                Some(
                    serde_json::to_value(ResumeData {
                        request,
                        returns: crate::ReturnOptions::default(),
                        caller: "direct".to_owned(),
                        submitted_at_ms,
                        capture: Some(snapshots.capture()),
                    })
                    .unwrap(),
                ),
            )
            .unwrap();
        snapshots.main.commit.clone()
    }

    type TestConnect<'a> = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = io::Result<Box<dyn crate::transport::Duplex>>>
                + Send
                + 'a,
        >,
    >;

    struct DirectPeer {
        platform: Platform,
        allow_have: watch::Sender<bool>,
        runs: Arc<std::sync::Mutex<Vec<(Uuid, String)>>>,
    }

    impl Connector for DirectPeer {
        fn connect(&self, _: Uuid) -> TestConnect<'_> {
            panic!("a resumed direct job must use its platform endpoint")
        }

        fn connect_to<'a>(
            &'a self,
            id: Uuid,
            instance: &'a str,
            _: Option<&'a str>,
        ) -> TestConnect<'a> {
            use motor_protocol::{read_frame_async as read, write_frame_async as write};
            assert_eq!(
                instance,
                if self.platform == Platform::Windows {
                    "windows"
                } else {
                    "macos"
                }
            );
            let platform = self.platform.clone();
            let mut allow_have = self.allow_have.subscribe();
            let runs = self.runs.clone();
            Box::pin(async move {
                let (client, mut peer) = tokio::io::duplex(64 * 1024);
                tokio::spawn(async move {
                    assert!(matches!(
                        read(&mut peer).await.unwrap(),
                        Some(Frame::Hello { .. })
                    ));
                    write(
                        &mut peer,
                        &Frame::Hello {
                            protocol_version: PROTOCOL_VERSION,
                            started: true,
                            default_branch_tip: false,
                            gate_jobs: true,
                            platforms: vec![if platform == Platform::Windows {
                                "windows".into()
                            } else {
                                "macos".into()
                            }],
                            return_paths: true,
                            return_chunked_max_bytes: None,
                            job_vm_memory_mib: None,
                            return_chunked: false,
                            queue_move: false,
                            sibling_paths: true,
                        },
                    )
                    .await
                    .unwrap();
                    let terminal = Frame::Terminal(TerminalRecord::new(
                        id,
                        Outcome::Exit { code: 23 },
                        1,
                        0,
                        0,
                    ));
                    while let Ok(Some(frame)) = read(&mut peer).await {
                        match frame {
                            Frame::Have { repositories, .. } => {
                                let _ = allow_have.wait_for(|ready| *ready).await;
                                write(
                                    &mut peer,
                                    &Frame::HaveReply {
                                        repositories,
                                        git_dependencies: Some(Vec::new()),
                                    },
                                )
                                .await
                                .unwrap();
                            }
                            Frame::Run(run) => {
                                assert_eq!(run.platform, Some(platform.clone()));
                                runs.lock().unwrap().push((run.job_id, run.snapshot_commit));
                                let mut accepted = Accepted::new(id, 0);
                                accepted.platform = Some(platform.clone());
                                write(&mut peer, &Frame::Accepted(accepted)).await.unwrap();
                                write(
                                    &mut peer,
                                    &Frame::Started {
                                        job_id: id,
                                        seq: 0,
                                        queue_wait_ms: 0,
                                        started_at_ms: 1,
                                        path_mapping: None,
                                    },
                                )
                                .await
                                .unwrap();
                                write(&mut peer, &terminal).await.unwrap();
                            }
                            Frame::Attach(_) => {
                                write(&mut peer, &terminal).await.unwrap();
                                break;
                            }
                            Frame::Heartbeat { .. } => {}
                            other => panic!("unexpected direct frame: {other:?}"),
                        }
                    }
                });
                Ok(Box::new(client) as Box<dyn crate::transport::Duplex>)
            })
        }
    }

    #[tokio::test]
    async fn unsent_windows_job_restarts_direct_placement() {
        assert_direct_restart(Platform::Windows).await;
    }

    #[tokio::test]
    async fn unsent_macos_job_restarts_direct_placement() {
        assert_direct_restart(Platform::Macos).await;
    }

    async fn assert_direct_restart(platform: Platform) {
        let host_key =
            ssh_key::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519)
                .unwrap()
                .public_key()
                .to_openssh()
                .unwrap();
        let config = Config {
            windows_runners: vec![crate::WindowsRunner {
                name: "windows".into(),
                host: "windows.example.invalid".into(),
                user: "runner".into(),
                host_key: host_key.clone(),
                instance: "windows".into(),
                state_root: "C:/motor/state".into(),
                ..Default::default()
            }],
            macos_runner: Some(crate::MacosRunner {
                host: "macos.example.invalid".into(),
                user: "motor".into(),
                host_key,
                instance: "macos".into(),
                state_root: "/Users/runner/state".into(),
                ..Default::default()
            }),
            ..Config::default()
        };
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let peer = Arc::new(DirectPeer {
            platform: platform.clone(),
            allow_have: watch::channel(false).0,
            runs: Arc::default(),
        });
        let before = Motor::with_connector(config.clone(), &root, peer.clone()).unwrap();
        let id = Uuid::now_v7();
        before
            .storage
            .create_authorized(
                id,
                120,
                None,
                (Some("previous-endpoint".into()), true),
                false,
                None,
            )
            .unwrap();
        let mut request = Harness::request(&repo).with_progress(true);
        request.platform = Some(platform);
        let snapshot = save_request(&before, id, request, crate::storage::now_ms());
        before.storage.shutdown().unwrap();
        drop(before);

        let after = Motor::with_connector(config, &root, peer.clone()).unwrap();
        after.resume_finishes().await;
        let mut stream = after.attach(AttachRequest::new(id, 0)).unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), stream.records.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(first, StreamRecord::Progress(ref p) if p.detail() == Some(NOTICE)),
            "{first:?}"
        );
        let queued = after.job_status(id).await.unwrap();
        assert_eq!(queued.state, "queued");
        assert_eq!(queued.waiting_on.as_deref(), Some(NOTICE));
        peer.allow_have.send_replace(true);
        let (_, terminal) = records(stream).await;
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
        assert_eq!(terminal.job_id, id);
        assert_eq!(*peer.runs.lock().unwrap(), [(id, snapshot)]);
        assert!(after.storage.job(id).unwrap().resume.is_none());
        after.close().await;
    }

    fn hosted_job(motor: &Motor, wait: u64) -> (Uuid, crate::HostedJobState) {
        let id = Uuid::now_v7();
        motor.storage.create(id, wait, None, None, false).unwrap();
        let route = crate::HostedJobState {
            fleet_routed: true,
            ..crate::HostedJobState::new(&motor.config)
        };
        motor.storage.hosted_route(id, route.clone()).unwrap();
        (id, route)
    }

    async fn assert_hosted_restart(sent: bool) {
        let h = Harness::new(if sent {
            Behavior::InterruptedAttach
        } else {
            Behavior::CompleteRun
        })
        .await;
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let before = test_motor(h.config(), &root, ssh.clone()).unwrap();
        let (id, route) = hosted_job(&before, 120);
        std::fs::write(repo.join("submitted.txt"), "contents when submitted").unwrap();
        let snapshot = save_capture(&before, id, &repo, crate::storage::now_ms());
        let (connection, old) = before
            .hosted_client(route)
            .run(id, &Harness::request(&repo), &before.storage)
            .await
            .unwrap();
        drop(connection);
        if sent {
            before.storage.run_sent(id, true).unwrap();
        }
        before.storage.shutdown().unwrap();
        drop(before);
        std::fs::write(
            repo.join("submitted.txt"),
            "unrelated edits after the restart",
        )
        .unwrap();

        let after = test_motor(h.config(), &root, ssh).unwrap();
        after.resume_finishes().await;
        let mut attached = after.attach(AttachRequest::new(id, 0)).unwrap();
        let mut noticed = false;
        let terminal = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match attached.records.recv().await.unwrap().unwrap() {
                    StreamRecord::Terminal(terminal) => break terminal,
                    StreamRecord::Progress(p) if p.detail() == Some(NOTICE) => noticed = true,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
        assert_eq!(terminal.job_id, id);
        assert!(noticed, "reattach never reported that placement resumed");
        drop(attached);
        assert!(after.storage.job(id).unwrap().resume.is_none());
        assert_eq!(h.runs.load(Ordering::SeqCst), 1);
        let bodies: Vec<serde_json::Value> = h
            .lease_bodies
            .lock()
            .unwrap()
            .iter()
            .map(|body| serde_json::from_slice(body).unwrap())
            .collect();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0]["queue_key"], id.to_string());
        assert_eq!(bodies[1]["queue_key"], bodies[0]["queue_key"]);
        assert_ne!(bodies[1]["job_id"], old.job_id);
        assert!(h
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| { matches!(frame, Frame::Run(run) if run.snapshot_commit == snapshot) }));
        super::super::pinned_routing_tests::until("release old restart booking", || {
            h.requests
                .lock()
                .unwrap()
                .contains(&format!("/v1/leases/{}/release", old.job_id))
        })
        .await;
        after.close().await;
    }

    #[tokio::test]
    async fn unsent_hosted_job_rejoins_the_same_queue_after_restart() {
        assert_hosted_restart(false).await;
    }

    #[tokio::test]
    async fn stored_resume_request_keeps_only_the_filtered_environment() {
        let h = Harness::new(Behavior::CompleteRun).await;
        let (scratch, repo) = committed_repo();
        let motor = test_motor(
            h.config(),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap();
        let mut request = Harness::request(&repo);
        request.env.insert("CI".into(), "true".into());
        request.env.insert(
            "CARGO_REGISTRY_TOKEN".into(),
            "must-not-be-persisted".into(),
        );
        let stream = motor.run(request).unwrap();
        let saved = motor.storage.job(stream.job_id).unwrap().resume.unwrap();
        assert_eq!(saved["request"]["env"], serde_json::json!({"CI": "true"}));
        assert!(!saved.to_string().contains("must-not-be-persisted"));
        drop(stream);
        motor.close().await;
    }

    #[tokio::test]
    async fn interrupted_hosted_upload_rebooks_after_restart() {
        assert_hosted_restart(true).await;
    }

    #[tokio::test]
    async fn finished_boat_interruption_rebooks_after_another_restart() {
        let boat = Boat::new(0, false).await;
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let before = test_motor(boat.config.clone(), &root, ssh.clone()).unwrap();
        let (id, route) = hosted_job(&before, 120);
        save_capture(&before, id, &repo, crate::storage::now_ms());
        let (connection, old) = before
            .hosted_client(route)
            .run(id, &Harness::request(&repo), &before.storage)
            .await
            .unwrap();
        drop(connection);
        before.storage.run_sent(id, true).unwrap();
        // Simulate a process that crashed mid-recovery: the server had confirmed
        // the upload was cut before the command started, that process saved the
        // proof and finished the old booking, then stopped before saving the new
        // booking.
        before.storage.save_interrupted_upload(id).unwrap();
        before
            .hosted_client(before.hosted_state(id).unwrap())
            .finish_never_ran(id, &before.storage)
            .await
            .unwrap();
        assert!(before.hosted_state(id).unwrap().finish_done);
        assert!(before.hosted_state(id).unwrap().terminal.is_none());
        before.storage.shutdown().unwrap();
        drop(before);

        let after = test_motor(boat.config.clone(), &root, ssh).unwrap();
        after.resume_finishes().await;
        let (_, terminal) = records(after.attach(AttachRequest::new(id, 0)).unwrap()).await;
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
        let calls = boat.requests.lock().unwrap().clone();
        let leases: Vec<_> = calls
            .iter()
            .filter(|(path, _)| path == "/v1/leases")
            .collect();
        assert_eq!(leases.len(), 2);
        assert_ne!(leases[1].1["job_id"], old.job_id);
        assert_eq!(leases[1].1["queue_key"], id.to_string());
        assert_eq!(
            calls
                .iter()
                .filter(|(path, body)| {
                    *path == format!("/v1/leases/{}/finish", old.job_id) && body["run_ms"] == 0
                })
                .count(),
            1
        );
        assert!(after.storage.job(id).unwrap().resume.is_none());
        after.close().await;
    }

    #[tokio::test]
    async fn pending_cancel_wins_even_with_an_expired_budget_and_missing_snapshot() {
        assert_recovery_fallback(true, 120, true, None).await;
    }

    async fn expired_hosted_restart(h: &Harness, root: &Path, repo: &Path) -> (Motor, Uuid) {
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let before = test_motor(h.config(), root, ssh.clone()).unwrap();
        let (id, _) = hosted_job(&before, 1);
        save_capture(
            &before,
            id,
            repo,
            crate::storage::now_ms().saturating_sub(2000),
        );
        before.storage.shutdown().unwrap();
        drop(before);
        let after = test_motor(h.config(), root, ssh).unwrap();
        after.resume_finishes().await;
        (after, id)
    }

    #[tokio::test(start_paused = true)]
    async fn expired_hosted_restart_probes_and_waits_for_a_busy_checkout() {
        let _clock = HeldClock::new();
        let waits = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(waits.clone());
        let h = Harness::new(Behavior::CompleteRun).await;
        h.lease_replies.lock().unwrap().push_back((
            503,
            serde_json::json!({"error":"no_capacity", "reason":"workspace_busy"}),
            "10",
        ));
        let (scratch, repo) = committed_repo();
        let (after, id) = expired_hosted_restart(&h, &scratch.0.join("state"), &repo).await;
        let job = tokio::spawn(records(after.attach(AttachRequest::new(id, 0)).unwrap()));
        until("the recovered checkout wait", || {
            waits.text().contains("hosted broker retry wait")
        })
        .await;
        let status = after.job_status(id).await.unwrap();
        assert_eq!(status.state, "queued");
        assert_eq!(
            status.waiting_on.as_deref(),
            Some("an earlier job on this checkout")
        );
        assert_eq!(lease_bodies(&h).len(), 1);
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(
            terminal_without_more_time(job).await.outcome,
            Outcome::Exit { code: 23 }
        );
        assert_eq!(lease_bodies(&h).len(), 2);
        assert_eq!(h.runs.load(Ordering::SeqCst), 1);
        after.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn expired_hosted_restart_uses_a_grant_without_extra_queue_budget() {
        let _clock = HeldClock::new();
        let h = Harness::new(Behavior::CompleteRun).await;
        let (scratch, repo) = committed_repo();
        let (after, id) = expired_hosted_restart(&h, &scratch.0.join("state"), &repo).await;
        let job = tokio::spawn(records(after.attach(AttachRequest::new(id, 0)).unwrap()));
        assert_eq!(
            terminal_without_more_time(job).await.outcome,
            Outcome::Exit { code: 23 }
        );
        assert_eq!(lease_bodies(&h).len(), 1);
        assert!(h
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| { matches!(frame, Frame::Run(run) if run.queue_wait_limit_s == 0) }));
        after.close().await;
    }

    fn assert_expired_restart(terminal: TerminalRecord) {
        assert_eq!(terminal.ran, Some(Ran::None));
        assert_eq!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::LostToRestart
            }
        );
        assert!(terminal
            .refusal_detail
            .unwrap()
            .contains("original queue-wait budget expired"));
    }

    #[tokio::test(start_paused = true)]
    async fn expired_hosted_restart_stops_after_one_capacity_refusal() {
        let _clock = HeldClock::new();
        let h = Harness::new(Behavior::CompleteRun).await;
        h.lease_replies.lock().unwrap().push_back((
            503,
            serde_json::json!({"error":"no_capacity"}),
            "5",
        ));
        let (scratch, repo) = committed_repo();
        let (after, id) = expired_hosted_restart(&h, &scratch.0.join("state"), &repo).await;
        let job = tokio::spawn(records(after.attach(AttachRequest::new(id, 0)).unwrap()));
        assert_expired_restart(terminal_without_more_time(job).await);
        assert_eq!(lease_bodies(&h).len(), 1);
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
        after.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn expired_hosted_restart_polls_provisioning_but_not_ordinary_capacity() {
        let _clock = HeldClock::new();
        for granted in [true, false] {
            let waits = crate::logging::Captured::default();
            let _logs = crate::logging::scoped(waits.clone());
            let h = Harness::new(Behavior::CompleteRun).await;
            h.lease_replies.lock().unwrap().push_back((
                202,
                serde_json::json!({"status":"provisioning", "retry_after_ms":5_000}),
                "",
            ));
            if !granted {
                h.lease_replies.lock().unwrap().push_back((
                    503,
                    serde_json::json!({"error":"no_capacity"}),
                    "5",
                ));
            }
            let (scratch, repo) = committed_repo();
            let (after, id) = expired_hosted_restart(&h, &scratch.0.join("state"), &repo).await;
            let job = tokio::spawn(records(after.attach(AttachRequest::new(id, 0)).unwrap()));
            until("the recovered provisioning wait", || {
                waits.text().contains("hosted broker retry wait")
            })
            .await;
            assert_eq!(lease_bodies(&h).len(), 1);
            tokio::time::advance(Duration::from_secs(5)).await;
            let terminal = terminal_without_more_time(job).await;
            if granted {
                assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
            } else {
                assert_expired_restart(terminal);
            }
            assert_eq!(lease_bodies(&h).len(), 2);
            assert_eq!(h.runs.load(Ordering::SeqCst), usize::from(granted));
            after.close().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn expired_hosted_restart_provisioning_window_does_not_reset() {
        let _clock = HeldClock::new();
        let waits = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(waits.clone());
        let h = Harness::new(Behavior::CompleteRun).await;
        h.lease_replies.lock().unwrap().extend(std::iter::repeat_n(
            (
                202,
                serde_json::json!({"status":"provisioning", "retry_after_ms":30_000}),
                "",
            ),
            12,
        ));
        let (scratch, repo) = committed_repo();
        let (after, id) = expired_hosted_restart(&h, &scratch.0.join("state"), &repo).await;
        for count in 1..=12 {
            until("the recovered provisioning wait", || {
                waits.text().matches("hosted broker retry wait").count() == count
            })
            .await;
            assert_eq!(after.job_status(id).await.unwrap().state, "queued");
            tokio::time::advance(Duration::from_secs(30)).await;
        }
        let job = tokio::spawn(records(after.attach(AttachRequest::new(id, 0)).unwrap()));
        assert_expired_restart(terminal_without_more_time(job).await);
        assert_eq!(lease_bodies(&h).len(), 12);
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
        after.close().await;
    }

    #[tokio::test]
    async fn missing_snapshot_commit_does_not_rebook() {
        assert_recovery_fallback(false, 120, true, Some("saved snapshot commit")).await;
    }

    async fn assert_recovery_fallback(
        cancel: bool,
        wait: u64,
        remove_repo: bool,
        cause: Option<&str>,
    ) {
        let h = Harness::new(Behavior::CompleteRun).await;
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let before = test_motor(h.config(), &root, ssh.clone()).unwrap();
        let (id, route) = hosted_job(&before, wait);
        save_capture(
            &before,
            id,
            &repo,
            if cancel {
                0
            } else {
                crate::storage::now_ms().saturating_sub(2000)
            },
        );
        if cancel {
            let (channel, _) = before
                .hosted_client(route)
                .run(id, &Harness::request(&repo), &before.storage)
                .await
                .unwrap();
            drop(channel);
            before.storage.cancel(id, true).unwrap();
            before.close().await;
        } else {
            before.storage.shutdown().unwrap();
            drop(before);
        }
        if remove_repo {
            std::fs::remove_dir_all(&repo).unwrap();
        }
        let after = test_motor(h.config(), &root, ssh).unwrap();
        after.resume_finishes().await;
        let (_, terminal) = records(after.attach(AttachRequest::new(id, 0)).unwrap()).await;
        assert_eq!(terminal.job_id, id);
        assert_eq!(terminal.ran, Some(Ran::None));
        if let Some(cause) = cause {
            assert_eq!(
                terminal.outcome,
                Outcome::RefusedBeforeStart {
                    reason: RefusalReason::LostToRestart
                }
            );
            assert!(
                terminal
                    .refusal_detail
                    .as_deref()
                    .is_some_and(|s| s.contains(cause)),
                "{terminal:?}"
            );
        } else {
            assert_eq!(terminal.outcome, Outcome::Cancelled);
        }
        assert!(after.storage.job(id).unwrap().resume.is_none());
        assert_eq!(h.lease_bodies.lock().unwrap().len(), usize::from(cancel));
        after.close().await;
    }

    #[test]
    fn startup_sweeps_only_transfer_spools() {
        let dir = cortexkit_test_support::ScratchDir::new("restart-spool-sweep");
        let old_upload = snapshot::Spool::new(&dir, Uuid::now_v7()).unwrap();
        let old_prepare = snapshot::Spool::new(&dir, Uuid::now_v7()).unwrap();
        std::fs::write(old_upload.0.join("bundle-0"), "interrupted upload").unwrap();
        std::fs::create_dir(dir.join("unrelated")).unwrap();
        snapshot::Spool::sweep(&dir).unwrap();
        assert!(!old_upload.0.exists());
        assert!(!old_prepare.0.exists());
        assert!(dir.join("unrelated").is_dir());
    }
}
