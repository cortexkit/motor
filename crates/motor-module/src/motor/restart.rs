use super::*;
use crate::hosted::queue_budget::QueueBudget;
use tokio::time::Instant;

pub(super) const NOTICE: &str = "resuming after a Remote Builds restart";
pub(super) use crate::hosted::CUT_UPLOAD_LABEL as CUT_UPLOAD_NOTICE;

/// Why a submission is placing its job again, while it still owns the job.
pub(super) struct Resuming {
    notice: &'static str,
    /// The runner's refusal of an upload cut while ck-motor kept running. The
    /// caller receives it unchanged if the job cannot be placed again in time.
    refusal: Option<TerminalRecord>,
}

#[derive(Debug)]
pub(super) struct InterruptedUpload(pub TerminalRecord);

impl std::fmt::Display for InterruptedUpload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("host confirmed an interrupted upload before the command started")
    }
}

impl std::error::Error for InterruptedUpload {}

/// The runner's refusal, when `error` reports an upload that was cut before
/// the command started.
pub(super) fn cut_upload(error: &io::Error) -> Option<&TerminalRecord> {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<InterruptedUpload>())
        .map(|cut| &cut.0)
}

pub(super) fn is_notice(detail: &str) -> bool {
    matches!(detail, NOTICE | CUT_UPLOAD_NOTICE) || is_result_notice(detail)
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct ResumeData<R = RunRequest, O = crate::ReturnOptions, C = String> {
    pub request: R,
    pub returns: O,
    pub caller: C,
    pub submitted_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<snapshot::SnapshotCapture>,
    /// The names of variables that were left out of `request`. The caller learns
    /// them once the job is accepted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_not_forwarded: Vec<String>,
}

pub(super) struct Restored {
    /// `None` when ck-motor stopped before the job's files were all copied. They
    /// are copied again then.
    pub snapshots: Option<Snapshots>,
    pub placement: PlacementBudget,
}

#[derive(Clone, Copy)]
pub(super) struct PlacementBudget {
    pub budget: QueueBudget,
    pub probe: bool,
    pub only_waiting: bool,
}

fn progress_notice(id: Uuid, notice: &str, inputs_captured_at_ms: Option<u64>) -> StreamRecord {
    let record = Progress::new(ProgressPhase::PlacementWait, 0, Some(notice.into()))
        .expect("resume progress detail is valid")
        .with_job_id(id);
    StreamRecord::Progress(match inputs_captured_at_ms {
        Some(at_ms) => record.with_inputs_captured_at_ms(at_ms),
        None => record,
    })
}

impl Motor {
    pub(super) fn restart_submission(&self, id: Uuid) -> Option<Submission> {
        let mut active = self.submissions.lock().unwrap();
        if active.contains_key(&id) {
            return None;
        }
        active.insert(
            id,
            SubmissionSignals {
                ready: watch::channel(()).0,
                resuming: Some(Resuming {
                    notice: NOTICE,
                    refusal: None,
                }),
            },
        );
        Some(Submission {
            motor: self.clone(),
            id,
        })
    }

    /// Marks this submission as placing its job again after a cut upload. The
    /// submission that sent the upload may still own the job; keep its entry,
    /// so waiting attaches stay subscribed.
    fn resubmit_cut_upload(&self, id: Uuid, refusal: TerminalRecord) -> Submission {
        self.submissions
            .lock()
            .unwrap()
            .entry(id)
            .or_insert_with(|| SubmissionSignals {
                ready: watch::channel(()).0,
                resuming: None,
            })
            .resuming = Some(Resuming {
            notice: CUT_UPLOAD_NOTICE,
            refusal: Some(refusal),
        });
        Submission {
            motor: self.clone(),
            id,
        }
    }

    /// What a caller sees while this job is being placed again.
    pub(super) fn resume_notice(&self, id: Uuid) -> Option<&'static str> {
        let submissions = self.submissions.lock().unwrap();
        Some(submissions.get(&id)?.resuming.as_ref()?.notice)
    }

    /// `resume_notice` for a job's wait text. Once a resumed job has asked for a
    /// server again it waits like any other, so the restart isn't the reason
    /// any more.
    pub(super) fn wait_notice(&self, id: Uuid, job: &crate::storage::Job) -> Option<&'static str> {
        self.resume_notice(id).filter(|notice| {
            *notice != NOTICE
                || !job
                    .hosted_route_ref()
                    .is_some_and(|route| route.lease_attempted)
        })
    }

    /// Whether `terminal` sends this job back to the queue instead of ending
    /// it. Only the job's result owner can carry that out.
    pub(super) fn rebooks_cut_upload(&self, id: Uuid, terminal: &TerminalRecord) -> bool {
        self.hosted_results.lock().unwrap().contains_key(&id)
            && self
                .storage
                .job(id)
                .is_some_and(|job| job.rebooks_cut_upload(terminal, crate::storage::now_ms()))
    }

    /// Runs a job's submission. The future is large and nests inside its
    /// caller's. Boxing it here, not in the caller, keeps the copies that
    /// construction makes off the stack while the job runs.
    pub(super) fn run_job_boxed<'a>(
        &'a self,
        id: Uuid,
        submission: (RunRequest, crate::ReturnOptions, String),
        env_not_forwarded: Vec<String>,
        budget: (u64, Option<Restored>),
        tx: &'a mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
    ) -> JobFuture<'a> {
        Box::pin(self.run_job_for_caller(id, submission, env_not_forwarded, budget, tx, wake))
    }

    /// Places the job again for as long as `result` reports a cut upload.
    /// `rebooks_cut_upload` limits how often that can happen. Boxed for the
    /// same reason as `run_job_boxed`.
    pub(super) fn recover_cut_uploads<'a>(
        &'a self,
        id: Uuid,
        mut result: io::Result<()>,
        tx: &'a mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
    ) -> JobFuture<'a> {
        Box::pin(async move {
            while let Some(terminal) = result.as_ref().err().and_then(cut_upload).cloned() {
                result = self
                    .restart_interrupted_upload(id, &terminal, tx, wake.clone())
                    .await;
            }
            result
        })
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
                let result = motor.run_restarted(id, &steps, wake.clone()).await;
                if let Err(error) = motor.recover_cut_uploads(id, result, &steps, wake).await {
                    let _ = steps.send(Err(error)).await;
                }
            });
            self.collect_hosted_result(id, owner, tx, records, producer);
        }
    }

    async fn restart_interrupted_upload(
        &self,
        id: Uuid,
        terminal: &TerminalRecord,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let live = self
            .hosted_state(id)
            .is_some_and(|route| route.run_delivery == crate::hosted::RunDelivery::Sent);
        let _submission = if live {
            let mut refusal = terminal.clone();
            refusal.job_id = id;
            refusal.retry_after_ms = None;
            refusal.refusal_detail = refusal.refusal_detail.map(bounded_detail);
            tracing::warn!(job_id = %id, step = "upload",
                cause = refusal.refusal_detail.as_deref().unwrap_or("no detail from the runner"),
                "hosted upload was cut before the command started; asking for a server again");
            self.resubmit_cut_upload(id, refusal)
        } else {
            self.restart_submission(id)
                .ok_or_else(|| io::Error::other("upload recovery already owns this job"))?
        };
        self.storage
            .save_interrupted_upload(id, terminal.queue_wait_ms)?;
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
        let refusal = self
            .submissions
            .lock()
            .unwrap()
            .get(&id)
            .and_then(|s| s.resuming.as_ref()?.refusal.clone());
        let terminal = match refusal {
            Some(refusal) => {
                tracing::warn!(job_id = %id, step = "upload", cause,
                    "could not place the job again after its upload was cut");
                self.storage.settle_cut_upload(id, refusal)?
            }
            None => self.storage.settle_restart(id, cause)?,
        };
        emit(tx, StreamRecord::Terminal(terminal)).await
    }

    pub(super) async fn restart_wait_expired(
        &self,
        id: Uuid,
        detail: Option<String>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<()> {
        // A live rebook already has a refusal from the runner. A recovered
        // submission has no live refusal to preserve when its budget runs out.
        let live_cut = self
            .submissions
            .lock()
            .unwrap()
            .get(&id)
            .and_then(|s| s.resuming.as_ref()?.refusal.as_ref())
            .is_some();
        if live_cut {
            return self
                .restart_refusal(id, "the original queue-wait budget expired", tx)
                .await;
        }
        let detail = detail.or_else(|| {
            let route = self
                .hosted_state(id)
                .filter(|route| route.runner_full_rebook)?;
            self.hosted_client(route).queue_wait_expiry_detail(None)
        });
        let refusal = TerminalRecord::new(
            id,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::QueueWaitExceeded,
            },
            0,
            0,
            0,
        )
        .with_refusal_detail(bounded_detail(
            detail.unwrap_or_else(|| "queue wait expired".into()),
        ));
        let terminal = self.storage.settle_never_started(id, refusal)?;
        emit(tx, StreamRecord::Terminal(terminal)).await
    }

    /// What a new submission is refused for before anything reads its folder,
    /// apart from the checks that `run_job_with_progress` makes itself. ck-motor
    /// may have stopped before it came to that.
    fn refusal_before_copy(&self, request: &RunRequest) -> Option<(RefusalReason, Option<String>)> {
        if !request.ignored_files.is_empty() && !self.config.allow_named_ignored_files {
            return Some((RefusalReason::NamedIgnoredFilesDisabled, None));
        }
        if request.memory_mib.is_some() && !self.config.memory_sizes {
            let detail = crate::setting_refusals::memory_sizes_off();
            return Some((RefusalReason::RequestRejected, Some(detail)));
        }
        let folders = [
            &request.workspace_key,
            &request.repository_root,
            &request.cwd,
        ];
        self.wsl
            .refusal(
                folders
                    .into_iter()
                    .chain(request.siblings.iter())
                    .map(Path::new),
            )
            .map(|message| (RefusalReason::WorkspaceKeyRejected, Some(message)))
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
        let only_waiting = hosted
            .as_ref()
            .is_some_and(|route| route.run_proven_unsent());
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
            env_not_forwarded,
        }) = data
        else {
            return self
                .restart_refusal(id, "the saved run request is unreadable", tx)
                .await;
        };
        let now = crate::storage::now_ms();
        let limit_ms = job.queue_wait_limit_s.saturating_mul(1000);
        // An older ck-motor didn't save what the job spent of its limit. All the
        // time since its submission counts then, a wait for its checkout too.
        let remaining = hosted
            .as_ref()
            .and_then(|route| route.queue_budget)
            .map_or_else(
                || limit_ms.saturating_sub(now.saturating_sub(submitted_at_ms)),
                |budget| budget.left_ms(job.queue_wait_limit_s, now),
            );
        // Ask the broker once before giving up on a hosted job that was never
        // sent: that count can be too high, and nobody asked for a server for the
        // job while ck-motor was stopped.
        let probe = remaining == 0
            && hosted
                .as_ref()
                .is_some_and(|route| !route.run_sent() && !route.runner_full_rebook);
        if remaining == 0 && !probe {
            return self.restart_wait_expired(id, None, tx).await;
        }
        if Instant::now()
            .checked_add(Duration::from_millis(limit_ms))
            .is_none()
        {
            return self
                .restart_refusal(id, "the saved queue-wait deadline is out of range", tx)
                .await;
        }
        let mut budget = QueueBudget::new(job.queue_wait_limit_s, limit_ms - remaining);
        // Once the caller was told that the files are copied, the folder may hold
        // something else, or be gone. A job that asked for a server had its files.
        let copy_again = capture.is_none()
            && job.inputs_captured.is_none()
            && hosted
                .as_ref()
                .is_some_and(|route| !route.booked_or_attempted() && route.lease_request.is_none());
        if capture.is_none() && !copy_again {
            return self
                .restart_refusal(id, "the saved snapshot is missing", tx)
                .await;
        }
        // The new acceptance replaces the saved one, which still has the names
        // for a job of an older ck-motor.
        let env_not_forwarded = job
            .submission
            .and_then(|record| record.accepted?.env_not_forwarded)
            .unwrap_or(env_not_forwarded);
        if request.progress() {
            let notice = self.resume_notice(id).unwrap_or(NOTICE);
            let captured = job.inputs_captured.map(|captured| captured.at_ms);
            emit(tx, progress_notice(id, notice, captured)).await?;
        }
        let Some(capture) = capture else {
            if let Some((reason, detail)) = self.refusal_before_copy(&request) {
                return self.refused(id, reason, None, detail, tx).await;
            }
            let restored = Restored {
                snapshots: None,
                placement: PlacementBudget {
                    budget,
                    probe,
                    only_waiting,
                },
            };
            return self
                .run_job_boxed(
                    id,
                    (request, returns, caller),
                    env_not_forwarded,
                    (remaining.div_ceil(1000), Some(restored)),
                    tx,
                    wake,
                )
                .await;
        };
        let parent = self.spool_root.clone();
        let config = self.config.clone();
        let cache = self.git_dependency_cache.clone();
        let network = request.network == Some(Network::Outbound);
        let snapshots = tokio::task::spawn_blocking(move || {
            capture
                .reopen(&config, &parent, id)?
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
        if self.pending(id) {
            return self.restart_wait_expired(id, None, tx).await;
        }
        if let Some(state) = hosted {
            // Status and `ck motor list` read from it what the job waits for.
            let progress = progress::Reporter::new(false, crate::hosted::lease_vcpus(&request))
                .with_platform(request.platform.as_ref())
                .with_job_id(id);
            let _health = self.observe_health_submission(
                id,
                request.platform.clone().unwrap_or(Platform::Linux),
                progress.clone(),
            );
            let client = self
                .hosted_client(state)
                .with_progress(progress)
                .with_cancellation(id, self.storage.clone(), wake.clone());
            let (cleanup_deadline, clock) = if probe {
                (
                    Instant::now() + crate::hosted::BROKER_TRANSPORT_BUDGET,
                    None,
                )
            } else {
                budget.run();
                (budget.deadline(), Some(&mut budget))
            };
            match tokio::time::timeout_at(
                cleanup_deadline,
                client.rebook_when_answered(id, &self.storage, clock),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(crate::hosted::Error::Shutdown)) => return Ok(()),
                Ok(Err(crate::hosted::Error::Cancelled)) => {
                    return self
                        .restart_refusal(id, "cancelled during restart recovery", tx)
                        .await;
                }
                Ok(Err(error)) => {
                    self.log_hosted_failure(id, "restart_rebook", error.code());
                    return self
                        .restart_refusal(id, "could not retire the previous hosted booking", tx)
                        .await;
                }
                Err(_) => {
                    return self
                        .restart_wait_expired(id, client.queue_wait_expiry_detail(None), tx)
                        .await
                }
            }
        }
        self.run_job_boxed(
            id,
            (request, returns, caller),
            env_not_forwarded,
            (
                remaining.div_ceil(1000),
                Some(Restored {
                    snapshots: Some(snapshots),
                    placement: PlacementBudget {
                        budget,
                        probe,
                        only_waiting,
                    },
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
            &request.siblings,
            &motor.spool_root,
            id,
            None,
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
                        env_not_forwarded: Vec::new(),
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

    async fn assert_hosted_restart(sent: bool, remove_worktree: bool) {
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
        let mut request = Harness::request(&repo).with_progress(true);
        let sibling = repo.with_file_name("linked-sibling");
        let checkout = if remove_worktree {
            let linked = repo.with_file_name("linked");
            let path = linked.to_str().unwrap();
            snapshot::git(&repo, &["worktree", "add", "--detach", path]).unwrap();
            let sibling_path = sibling.to_str().unwrap();
            snapshot::git(&repo, &["worktree", "add", "--detach", sibling_path]).unwrap();
            std::fs::write(
                sibling.join("sibling.txt"),
                "sibling contents when submitted",
            )
            .unwrap();
            request.siblings.push(sibling_path.into());
            request.workspace_key = path.into();
            request.cwd = path.into();
            linked
        } else {
            repo.clone()
        };
        std::fs::write(checkout.join("submitted.txt"), "contents when submitted").unwrap();
        let snapshot = save_request(&before, id, request.clone(), crate::storage::now_ms());
        let (connection, old) = before
            .hosted_client(route)
            .run(id, &request, &before.storage)
            .await
            .unwrap();
        drop(connection);
        if sent {
            before.storage.run_sent(id, true).unwrap();
        }
        before.storage.shutdown().unwrap();
        drop(before);
        if remove_worktree {
            for path in [&checkout, &sibling] {
                snapshot::git(
                    &repo,
                    &["worktree", "remove", "--force", path.to_str().unwrap()],
                )
                .unwrap();
                assert!(!path.exists());
            }
        } else {
            std::fs::write(
                checkout.join("submitted.txt"),
                "unrelated edits after the restart",
            )
            .unwrap();
        }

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
        let siblings: Vec<_> = request
            .siblings
            .iter()
            .map(|path| CALLER.wire_path(path).unwrap())
            .collect();
        assert!(h.frames.lock().unwrap().iter().any(|frame| {
            matches!(frame, Frame::Run(run) if run.snapshot_commit == snapshot
                && run.siblings.iter().map(|s| &s.canonical_path).eq(&siblings))
        }));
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
        assert_hosted_restart(false, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_offline_survives_restart_and_rebooking_with_an_online_default() {
        let _clock = HeldClock::new();
        let waits = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(waits.clone());
        let h = Harness::new(Behavior::CompleteRun).await;
        h.lease_replies.lock().unwrap().push_back((
            503,
            serde_json::json!({"error":"no_capacity"}),
            "30",
        ));
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let config = Config {
            network_routing: true,
            linux_jobs_online_by_default: true,
            ..h.config()
        };
        let before = test_motor(config.clone(), &root, ssh.clone()).unwrap();
        let request = Harness::request(&repo).with_network(Network::from("offline".to_owned()));
        let stream = before.run(request).unwrap();
        let id = stream.job_id;
        let saved = before.storage.job(id).unwrap().resume.unwrap();
        assert!(saved["request"].get("network").is_none(), "{saved}");
        until("the original broker wait", || {
            waits.text().contains("hosted broker retry wait")
        })
        .await;
        drop(stream);
        before.close().await;

        let after = test_motor(config, &root, ssh).unwrap();
        assert!(after.storage.job(id).unwrap().resume.unwrap()["request"]
            .get("network")
            .is_none());
        after.resume_finishes().await;
        let job = tokio::spawn(records(after.attach(AttachRequest::new(id, 0)).unwrap()));
        let terminal = terminal_without_more_time(job).await;
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
        let bookings = lease_bodies(&h);
        assert_eq!(bookings.len(), 2);
        assert_eq!(bookings[0]["queue_key"], id.to_string());
        assert_eq!(bookings[1]["queue_key"], bookings[0]["queue_key"]);
        assert_ne!(bookings[1]["job_id"], bookings[0]["job_id"]);
        assert!(bookings.iter().all(|body| body["net"] == false));
        assert_eq!(h.runs.load(Ordering::SeqCst), 1);
        assert!(h
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| { matches!(frame, Frame::Run(run) if run.network.is_none()) }));
        after.close().await;
    }

    /// Runs a job whose ck-motor stopped before it had saved a copy of its files.
    /// `copied_at_ms` is when the job's caller was told that they are copied.
    async fn restart_without_a_copy(
        request: impl FnOnce(RunRequest) -> RunRequest,
        copied_at_ms: Option<u64>,
    ) -> (Vec<StreamRecord>, TerminalRecord, crate::storage::Job) {
        let h = Harness::new(Behavior::CompleteRun).await;
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let before = test_motor(h.config(), &root, ssh.clone()).unwrap();
        let (id, _) = hosted_job(&before, 120);
        let data = ResumeData {
            request: request(Harness::request(&repo).with_progress(true)),
            returns: crate::ReturnOptions::default(),
            caller: "direct".to_owned(),
            submitted_at_ms: crate::storage::now_ms(),
            capture: None,
            env_not_forwarded: vec!["DEPLOY_TOKEN".into()],
        };
        before
            .storage
            .save_resume(id, Some(serde_json::to_value(data).unwrap()))
            .unwrap();
        // A caller that asks again with its key gets the saved acceptance.
        let mut job = before.storage.job(id).unwrap();
        job.submission = Some(submission_key::KeyRecord {
            principal: "reserved:aft".into(),
            key: "caller:copied-again".into(),
            digest: "digest".into(),
            run_sent: false,
            accepted: None,
        });
        before.storage.insert_job(id, job).unwrap();
        if let Some(at_ms) = copied_at_ms {
            let captured = crate::storage::inputs_captured::InputsCaptured {
                at_ms,
                progress: true,
            };
            before
                .storage
                .save_snapshot(id, serde_json::Value::Null, Some(captured))
                .unwrap();
        }
        before.close().await;

        let config = Config {
            memory_sizes: false,
            ..h.config()
        };
        let after = test_motor(config, &root, ssh).unwrap();
        after.resume_finishes().await;
        let mut attached = after.attach(AttachRequest::new(id, 0)).unwrap();
        let mut records = Vec::new();
        let terminal = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match attached.records.recv().await.unwrap().unwrap() {
                    StreamRecord::Terminal(terminal) => break terminal,
                    record => records.push(record),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(terminal.job_id, id);
        drop(attached);
        let job = after.storage.job(id).unwrap();
        after.close().await;
        let asked = usize::from(terminal.outcome == Outcome::Exit { code: 23 });
        assert_eq!(lease_bodies(&h).len(), asked);
        (records, terminal, job)
    }

    #[tokio::test]
    async fn files_that_were_still_being_copied_are_copied_again_after_a_restart() {
        let (records, terminal, job) = restart_without_a_copy(|request| request, None).await;
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
        assert!(
            records.iter().any(|record| matches!(record,
                StreamRecord::Progress(p) if p.inputs_captured_at_ms().is_some())),
            "the caller must learn that the folder is free: {records:?}"
        );
        assert!(job.inputs_captured.is_some());
        let accepted = job.submission.unwrap().accepted.unwrap();
        assert_eq!(
            accepted.env_not_forwarded,
            Some(vec!["DEPLOY_TOKEN".to_owned()])
        );
    }

    #[tokio::test]
    async fn a_folder_that_was_called_free_is_not_copied_again_after_a_restart() {
        let (_, terminal, _) = restart_without_a_copy(|request| request, Some(7)).await;
        assert_eq!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::LostToRestart
            }
        );
        assert_eq!(
            terminal.refusal_detail(),
            Some("the saved snapshot is missing")
        );
    }

    /// ck-motor may have stopped before it checked its settings for the job.
    #[tokio::test]
    async fn a_second_copy_after_a_restart_still_needs_the_settings_that_the_job_uses() {
        let (_, terminal, _) = restart_without_a_copy(
            |mut request| {
                request.ignored_files = vec![".env".into()];
                request
            },
            None,
        )
        .await;
        assert_eq!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::NamedIgnoredFilesDisabled
            }
        );
        let (_, terminal, _) =
            restart_without_a_copy(|request| request.with_memory_mib(4096), None).await;
        assert_eq!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RequestRejected
            }
        );
    }

    /// A job that got a server, and whose ck-motor then went away before it sent
    /// anything there. Gives the ID of that booking.
    async fn crashed_before_run(
        h: &Harness,
        root: &Path,
        repo: &Path,
        broker_url: &str,
    ) -> (Uuid, String) {
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let before = test_motor(h.config(), root, ssh).unwrap();
        let (id, route) = hosted_job(&before, 120);
        save_capture(&before, id, repo, crate::storage::now_ms());
        let (connection, old) = before
            .hosted_client(route)
            .run(id, &Harness::request(repo), &before.storage)
            .await
            .unwrap();
        drop(connection);
        before
            .storage
            .hosted_update(id, |route| route.broker_url = broker_url.into())
            .unwrap();
        before.storage.shutdown().unwrap();
        (id, old.job_id.clone())
    }

    // Windows takes two seconds to refuse a connection to a closed local port.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_resumed_job_waits_for_the_network_and_then_runs() {
        use crate::hosted::tests::broker_outage::{closed_port, Outage};
        let h = Harness::new(Behavior::CompleteRun).await;
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        // The broker refuses connections when ck-motor starts again.
        let port = closed_port();
        let url = format!("http://{}", port.local_addr().unwrap());
        let (id, old) = crashed_before_run(&h, &root, &repo, &url).await;
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let after = test_motor(h.config(), &root, ssh).unwrap();
        after.resume_finishes().await;
        until("a status that says why the job waits", || {
            after
                .health_progress
                .lock()
                .unwrap()
                .get(&id)
                .and_then(|(_, reporter)| reporter.hosted_lease_wait())
                .is_some_and(|wait| wait.cause == wait_cause::WaitCause::Unreachable)
        })
        .await;
        assert!(after.storage.job(id).unwrap().resume.is_some());
        let broker = h.route.broker_url.strip_prefix("http://").unwrap();
        let _broker = Outage::on(port, broker, Some(Duration::ZERO));
        let (_, terminal) = records(after.attach(AttachRequest::new(id, 0)).unwrap()).await;
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
        let bodies = lease_bodies(&h);
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[1]["queue_key"], id.to_string());
        assert_ne!(bodies[1]["job_id"], old);
        assert!(h
            .requests
            .lock()
            .unwrap()
            .contains(&format!("/v1/leases/{old}/release")));
        assert_eq!(h.runs.load(Ordering::SeqCst), 1);
        after.close().await;
    }

    #[tokio::test]
    async fn a_resumed_job_ends_when_the_broker_refuses_to_release_its_booking() {
        let h = Harness::new(Behavior::CompleteRun).await;
        h.release_replies.lock().unwrap().push_back((
            409,
            serde_json::json!({"error":"job_conflict"}),
            "",
        ));
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let (id, _) = crashed_before_run(&h, &root, &repo, &h.route.broker_url).await;
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let after = test_motor(h.config(), &root, ssh).unwrap();
        after.resume_finishes().await;
        let (_, terminal) = records(after.attach(AttachRequest::new(id, 0)).unwrap()).await;
        assert_eq!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::LostToRestart
            }
        );
        assert_eq!(
            terminal.refusal_detail(),
            Some("could not retire the previous hosted booking")
        );
        assert_eq!(lease_bodies(&h).len(), 1);
        after.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn rebooked_hosted_queue_wait_expires_with_the_brokers_detail() {
        let _clock = HeldClock::new();
        for (platform, advice) in [
            (Platform::Macos, ""),
            (Platform::Linux, "; at most 12 GiB can start sooner"),
        ] {
            let waits = crate::logging::Captured::default();
            let _logs = crate::logging::scoped(waits.clone());
            let h = Harness::new(Behavior::CompleteRun).await;
            let capacity = serde_json::json!({"error":"no_capacity", "overflow": {
                "blocked_by": ["memory"], "max_mem_mib": 12_288
            }});
            h.lease_replies
                .lock()
                .unwrap()
                .extend([(503, capacity.clone(), "30"), (503, capacity, "30")]);
            let (scratch, repo) = committed_repo();
            let root = scratch.0.join("state");
            let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
            let before = test_motor(h.config(), &root, ssh.clone()).unwrap();
            let stream = before
                .run(
                    Harness::request(&repo)
                        .with_platform(platform.clone())
                        .with_queue_wait_limit_s(60),
                )
                .unwrap();
            let id = stream.job_id;
            until("the original broker wait", || {
                waits.text().matches("hosted broker retry wait").count() == 1
            })
            .await;
            before
                .storage
                .hosted_update(id, |route| {
                    route.queue_budget.as_mut().unwrap().spend(40_000);
                })
                .unwrap();
            drop(stream);
            before.close().await;

            let after = test_motor(h.config(), &root, ssh).unwrap();
            after.resume_finishes().await;
            let job = tokio::spawn(records(after.attach(AttachRequest::new(id, 0)).unwrap()));
            until("the resumed broker wait", || {
                waits.text().matches("hosted broker retry wait").count() == 2
            })
            .await;
            let bookings = lease_bodies(&h);
            assert_eq!(bookings.len(), 2);
            assert_eq!(bookings[0]["queue_key"], id.to_string());
            assert_eq!(bookings[1]["queue_key"], bookings[0]["queue_key"]);
            assert_ne!(bookings[1]["job_id"], bookings[0]["job_id"]);
            assert_eq!(after.job_status(id).await.unwrap().state, "queued");
            assert!(!job.is_finished());
            tokio::time::advance(Duration::from_secs(20)).await;

            let terminal = terminal_without_more_time(job).await;
            assert_eq!(terminal.job_id, id);
            assert_eq!(terminal.ran, Some(Ran::None));
            assert_eq!(
                terminal.outcome,
                Outcome::RefusedBeforeStart {
                    reason: RefusalReason::QueueWaitExceeded
                },
                "{platform:?}: {terminal:?}"
            );
            assert_eq!(terminal.retry_after_ms(), Some(30_000));
            assert_eq!(terminal.refusal_detail(), Some(format!(
                "hosted_capacity; queue wait expired; final_cause=hosted_capacity; last_response=hosted_capacity{advice}"
            ).as_str()));
            assert_eq!(h.runs.load(Ordering::SeqCst), 0);
            after.close().await;
        }
    }

    #[tokio::test]
    async fn unsent_hosted_job_with_removed_linked_worktree_restarts_from_capture() {
        assert_hosted_restart(false, true).await;
    }

    #[tokio::test]
    async fn a_removed_worktree_can_be_placed_when_no_lease_was_requested_before_the_restart() {
        let h = Harness::new(Behavior::CompleteRun).await;
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let linked = repo.with_file_name("linked");
        let path = linked.to_str().unwrap();
        snapshot::git(&repo, &["worktree", "add", "--detach", path]).unwrap();
        let mut request = Harness::request(&repo).with_progress(true);
        request.workspace_key = path.into();
        request.cwd = path.into();
        let before = test_motor(h.config(), &root, ssh.clone()).unwrap();
        let (id, _) = hosted_job(&before, 120);
        save_request(&before, id, request, crate::storage::now_ms());
        let salt = before.storage.hosted_salt.get().await.unwrap();
        let canonical = crate::local_files::canonicalize(&linked).unwrap();
        let known_to_runners = CALLER.wire_path(canonical.to_str().unwrap()).unwrap();
        let expected = crate::hosted::keyed_hash(&salt, "ck-ws-v1", &known_to_runners);
        before.close().await;
        snapshot::git(&repo, &["worktree", "remove", "--force", path]).unwrap();

        let after = test_motor(h.config(), &root, ssh).unwrap();
        after.resume_finishes().await;
        let (_, terminal) = records(after.attach(AttachRequest::new(id, 0)).unwrap()).await;
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
        // The broker keeps recognizing the checkout by its path.
        assert_eq!(lease_bodies(&h)[0]["workspace_key_hash"], expected);
        after.close().await;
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
        assert_hosted_restart(true, false).await;
    }

    #[tokio::test]
    async fn interrupted_upload_with_expired_restart_budget_is_a_queue_refusal() {
        let h = Harness::new(Behavior::InterruptedAttach).await;
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let before = test_motor(h.config(), &root, ssh.clone()).unwrap();
        let (id, route) = hosted_job(&before, 1);
        save_capture(
            &before,
            id,
            &repo,
            crate::storage::now_ms().saturating_sub(2000),
        );
        let (connection, _) = before
            .hosted_client(route)
            .run(id, &Harness::request(&repo), &before.storage)
            .await
            .unwrap();
        drop(connection);
        before.storage.run_sent(id, true).unwrap();
        before
            .storage
            .hosted_update(id, |route| {
                route.queue_budget.as_mut().unwrap().spend(1_000);
            })
            .unwrap();
        before.storage.shutdown().unwrap();
        drop(before);

        let after = test_motor(h.config(), &root, ssh).unwrap();
        after.resume_finishes().await;
        let (_, terminal) = records(after.attach(AttachRequest::new(id, 0)).unwrap()).await;
        assert_expired_restart(&terminal, "queue wait expired");
        assert_eq!(lease_bodies(&h).len(), 1);
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
        after.close().await;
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
        before.storage.save_interrupted_upload(id, 0).unwrap();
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
            .any(|frame| { matches!(frame, Frame::Run(run) if run.queue_wait_limit_s == 1) }));
        after.close().await;
    }

    fn assert_expired_restart(terminal: &TerminalRecord, detail: &str) {
        assert_eq!(terminal.ran, Some(Ran::None));
        assert_eq!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::QueueWaitExceeded
            }
        );
        assert_eq!(terminal.refusal_detail(), Some(detail));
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
        assert_expired_restart(
            &terminal_without_more_time(job).await,
            "hosted_capacity; queue wait expired; final_cause=hosted_capacity; last_response=hosted_capacity",
        );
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
                assert_expired_restart(
                    &terminal,
                    "hosted_capacity; queue wait expired; final_cause=hosted_capacity; last_response=hosted_capacity; mixed_answers=true; using last definite answer",
                );
            }
            assert_eq!(lease_bodies(&h).len(), 2);
            assert_eq!(h.runs.load(Ordering::SeqCst), usize::from(granted));
            after.close().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn expired_hosted_restart_provisioning_window_does_not_reset() {
        // Twelve minutes of 30-second waits, the broker's longest start claim.
        const REPLIES: usize = 24;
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
            REPLIES,
        ));
        let (scratch, repo) = committed_repo();
        let (after, id) = expired_hosted_restart(&h, &scratch.0.join("state"), &repo).await;
        for count in 1..=REPLIES {
            until("the recovered provisioning wait", || {
                waits.text().matches("hosted broker retry wait").count() == count
            })
            .await;
            assert_eq!(after.job_status(id).await.unwrap().state, "queued");
            tokio::time::advance(Duration::from_secs(30)).await;
        }
        let job = tokio::spawn(records(after.attach(AttachRequest::new(id, 0)).unwrap()));
        assert_expired_restart(
            &terminal_without_more_time(job).await,
            "hosted_provisioning; queue wait expired; final_cause=hosted_provisioning; last_response=hosted_provisioning",
        );
        assert_eq!(lease_bodies(&h).len(), REPLIES);
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
        after.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_resumed_job_waits_until_the_vault_recognises_the_module() {
        use crate::hosted::account::tests::{refusal, token, FakeVault};
        let _clock = HeldClock::new();
        let logs = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(logs.clone());
        let h = Harness::new(Behavior::CompleteRun).await;
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let before = test_motor(h.config(), &root, ssh.clone()).unwrap();
        let (id, _) = hosted_job(&before, 120);
        // The fixture's broker is plain HTTP, so only the job's saved route can
        // name the account as its token source.
        before
            .storage
            .hosted_update(id, |route| {
                route.token_source = crate::BrokerTokenSource::CkAccount;
            })
            .unwrap();
        save_capture(&before, id, &repo, crate::storage::now_ms());
        before.close().await;

        let vault = FakeVault::new(vec![
            Ok(refusal("not_found")),
            Ok(token("hosted-test-bearer")),
        ]);
        let after = crate::Motor::with_connector(h.config(), &root, ssh)
            .unwrap()
            .with_module_secrets(crate::hosted_salt::tests::FakeVault::starting(
                Some(vec![7; 32]),
                1,
            ))
            .with_account_tokens(vault.starting_client());
        after.resume_finishes().await;
        let job = tokio::spawn(records(after.attach(AttachRequest::new(id, 0)).unwrap()));
        until("the wait for the placement key", || {
            logs.text()
                .contains("the vault has not recognised ck-motor yet")
        })
        .await;
        tokio::time::advance(Duration::from_millis(1001)).await;
        until("the wait for the account token", || {
            logs.text().contains("hosted account retry wait")
        })
        .await;
        assert!(!job.is_finished());
        tokio::time::advance(Duration::from_millis(1001)).await;
        let terminal = terminal_without_more_time(job).await;
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
        assert_eq!(h.runs.load(Ordering::SeqCst), 1);
        after.close().await;
    }

    #[tokio::test]
    async fn expired_runner_full_rebook_does_not_contact_the_broker() {
        let h = Harness::new(Behavior::CompleteRun).await;
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let before = test_motor(h.config(), &root, ssh.clone()).unwrap();
        let (id, _) = hosted_job(&before, 1);
        save_capture(
            &before,
            id,
            &repo,
            crate::storage::now_ms().saturating_sub(2000),
        );
        before
            .storage
            .hosted_update(id, |route| route.runner_full_rebook = true)
            .unwrap();
        before.close().await;

        let after = test_motor(h.config(), &root, ssh).unwrap();
        after.resume_finishes().await;
        let (_, terminal) = records(after.attach(AttachRequest::new(id, 0)).unwrap()).await;
        assert_expired_restart(
            &terminal,
            "hosted_host_full; queue wait expired; final_cause=hosted_host_full",
        );
        assert!(lease_bodies(&h).is_empty());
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
        // Expire the queue budget without making the fixture old enough for
        // storage to forget the job before the broker sees its lease request.
        let age_ms = if cancel { (wait + 1) * 1000 } else { 2000 };
        save_capture(
            &before,
            id,
            &repo,
            crate::storage::now_ms().saturating_sub(age_ms),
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
