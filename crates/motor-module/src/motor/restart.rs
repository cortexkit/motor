use super::*;
use tokio::time::Instant;

pub(super) const NOTICE: &str = "resuming after a Remote Builds restart";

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
    pub deadline: Instant,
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

    pub(super) fn restart_hosted_placement(&self) {
        for (id, job) in self.storage.health_jobs() {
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
        let Some(deadline) = Instant::now()
            .checked_add(Duration::from_millis(remaining))
            .filter(|_| remaining != 0)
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
        if self.pending(id) || Instant::now() >= deadline {
            return self
                .restart_refusal(id, "the original queue-wait budget expired", tx)
                .await;
        }
        if let Some(state) = hosted {
            let client = self.hosted_client(state);
            match tokio::time::timeout_at(deadline, client.rebook_after_restart(id, &self.storage))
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
        }
        self.run_job_for_caller(
            id,
            (request, returns, caller),
            Vec::new(),
            (
                remaining.div_ceil(1000),
                Some(Restored {
                    snapshots,
                    deadline,
                }),
            ),
            tx,
            wake,
        )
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn save_capture(motor: &Motor, id: Uuid, repo: &Path, submitted_at_ms: u64) -> String {
        let request = Harness::request(repo).with_progress(true);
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
        // The intermediate process observed TransferInterrupted, journaled that
        // proof, and finished the old booking before it could persist the re-book.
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
        assert_recovery_fallback(true, 0, true, None).await;
    }

    #[tokio::test]
    async fn exhausted_original_queue_budget_does_not_rebook() {
        assert_recovery_fallback(false, 1, false, Some("original queue-wait budget expired")).await;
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
        let (id, _) = hosted_job(&before, wait);
        save_capture(
            &before,
            id,
            &repo,
            crate::storage::now_ms().saturating_sub(2000),
        );
        if cancel {
            before.storage.cancel(id, true).unwrap();
        }
        before.storage.shutdown().unwrap();
        drop(before);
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
        assert!(h.lease_bodies.lock().unwrap().is_empty());
        after.close().await;
    }

    #[test]
    fn startup_sweeps_only_transfer_spools() {
        let dir = cortexkit_test_support::ScratchDir::new("restart-spool-sweep");
        let old_upload = snapshot::Spool::new(&dir, Uuid::now_v7()).unwrap();
        let old_prepare = snapshot::Spool::new(&dir, Uuid::now_v7()).unwrap();
        std::fs::write(old_upload.0.join("bundle-0"), "interrupted upload").unwrap();
        std::fs::create_dir(dir.join("transfer-unrecognized")).unwrap();
        snapshot::Spool::sweep(&dir).unwrap();
        assert!(!old_upload.0.exists());
        assert!(!old_prepare.0.exists());
        assert!(dir.join("transfer-unrecognized").is_dir());
    }
}
