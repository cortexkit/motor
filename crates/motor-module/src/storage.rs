pub(crate) mod checkout_copies;
mod compaction;
pub(crate) mod history;
pub(crate) mod inputs_captured;
mod journal;
mod operator_marks;
pub(crate) use journal::{verify_store, StoreIssue, FORMAT_VERSION};
#[cfg(test)]
mod journal_tests;
#[cfg(test)]
pub(crate) mod legacy_fixtures;
#[cfg(test)]
mod settlement_tests;
#[cfg(test)]
mod submission_tests;
#[cfg(test)]
pub(crate) use journal::durable_value;

use fs2::FileExt;
use motor_protocol::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// How often one job may return to the queue after its upload was cut while
/// ck-motor kept running.
const MAX_UPLOAD_REBOOKS: u8 = 2;
// Keep routing and local refusal history for at least the runner's replay horizon,
// starting at successful terminal delivery or the caller's latest access.
const RETENTION_MS: u64 = 24 * 60 * 60 * 1000;
const RETENTION_RENEWAL_MS: u64 = 60 * 1000;
// Let jobs with no observed terminal outlive their retention deadline by this
// grace period. Keep active streams, pending cancels, and unfinished hosted work.
const STALE_GRACE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
// Only records whose stored keys are exactly local_terminal, pending_cancel,
// and queue_wait_limit_s use this migration horizon. Agent jobs can run without
// a timeout, so mint time alone cannot expire current job records.
const LEGACY_RETENTION_MS: u64 = 49 * 60 * 60 * 1000;
const MAX_VERIFIED_TIPS: usize = 256;
const MAX_FAILED_TIPS: usize = 256;
const FAILED_TIP_TTL: Duration = Duration::from_secs(60);
/// The stored `routed_direct_reason` of a job the broker answered `no_host_fits`.
const NO_HOST_FITS: &str = "no_host_fits";

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Job {
    // Keep bad resume data from making the job (or the rest of the store) unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) resume: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<crate::motor::submission_key::KeyRecord>,
    #[serde(skip)]
    pub(crate) legacy_shape: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted: Option<crate::hosted::HostedJobState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_result: Option<ReturnResult>,
    /// The `cwd` of an `exec-remote/v1` request that asked for returned files.
    /// Only such requests set it. It marks the stored return result as one the
    /// agent route forwards, and turns the absolute paths the runner reports
    /// back into the cwd-relative paths the caller asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_cwd: Option<String>,
    /// The returned-file paths of a chunked agent request or a direct CLI
    /// request, exactly as sent. Manifests echo these spellings; direct attach
    /// also needs the list to report a legacy all-or-nothing return failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_requested: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_cap_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_secret_hash: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gate_job: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_instance: Option<String>,
    /// Legacy direct Windows jobs used this marker. Do not send their follow-ups
    /// to Linux even if the old instance name matches the Linux instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) direct_run_committed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<JobAttribution>,
    pub queue_wait_limit_s: u64,
    pub pending_cancel: bool,
    pub local_terminal: Option<TerminalRecord>,
    /// A status summary only; output replays still attach to the runner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_terminal: Option<TerminalRecord>,
    /// Health-only retirement horizon. MAX means no timeout. Older clients can
    /// drop it on rollback, so execution and recovery must not depend on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) health_deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_observed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_delivered_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_key: Option<String>,
    /// Runner job ID for a legacy resubmission. The caller continues to use
    /// the original job ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_server_job_id: Option<Uuid>,
    /// Why a legacy repository-routed job was
    /// sent to the build server instead, before any hosted placement. Set
    /// together with removing the job's hosted route, so a restart or a later
    /// attach treats it as an ordinary build-server job. The only reason so
    /// far is `no_host_fits`: no hosted host could ever hold its vCPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routed_direct_reason: Option<String>,
    /// The `max_vcpus` the broker's `no_host_fits` answer named when the job
    /// was sent to the build server for that reason; None when it named none.
    /// A build-server `runner_full` refusal of such a job repeats it, so the
    /// caller sees the largest size each route serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routed_direct_hosted_max_vcpus: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) inputs_captured: Option<inputs_captured::InputsCaptured>,
    /// `ck motor first` put this job first. Only shown, never decided on; an
    /// older ck-motor drops it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) went_first: bool,
    /// `ck motor cancel --any` ended this job, so the cancel didn't come from
    /// whoever started it. Only shown, never decided on; an older ck-motor
    /// drops it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) ended_by_other: bool,
}
// Journal equality follows the serialized record. The migration marker is only
// in-memory bookkeeping and must not turn an unchanged record into an upsert.
impl PartialEq for Job {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            resume,
            submission,
            legacy_shape: _,
            hosted,
            return_result,
            return_cwd,
            return_requested,
            return_cap_bytes,
            direct_secret_hash,
            gate_job,
            runner_instance,
            direct_run_committed,
            attribution,
            queue_wait_limit_s,
            pending_cancel,
            local_terminal,
            remote_terminal,
            health_deadline_ms,
            terminal_observed_at_ms,
            terminal_delivered_at_ms,
            retain_until_ms,
            workspace_key,
            build_server_job_id,
            routed_direct_reason,
            routed_direct_hosted_max_vcpus,
            inputs_captured,
            went_first,
            ended_by_other,
        } = self;
        resume == &other.resume
            && submission == &other.submission
            && hosted == &other.hosted
            && return_result == &other.return_result
            && return_cwd == &other.return_cwd
            && return_requested == &other.return_requested
            && return_cap_bytes == &other.return_cap_bytes
            && direct_secret_hash == &other.direct_secret_hash
            && gate_job == &other.gate_job
            && runner_instance == &other.runner_instance
            && direct_run_committed == &other.direct_run_committed
            && attribution == &other.attribution
            && queue_wait_limit_s == &other.queue_wait_limit_s
            && pending_cancel == &other.pending_cancel
            && local_terminal == &other.local_terminal
            && remote_terminal == &other.remote_terminal
            && health_deadline_ms == &other.health_deadline_ms
            && terminal_observed_at_ms == &other.terminal_observed_at_ms
            && terminal_delivered_at_ms == &other.terminal_delivered_at_ms
            && retain_until_ms == &other.retain_until_ms
            && workspace_key == &other.workspace_key
            && build_server_job_id == &other.build_server_job_id
            && routed_direct_reason == &other.routed_direct_reason
            && routed_direct_hosted_max_vcpus == &other.routed_direct_hosted_max_vcpus
            && inputs_captured == &other.inputs_captured
            && went_first == &other.went_first
            && ended_by_other == &other.ended_by_other
    }
}
impl Job {
    pub(crate) fn interrupted_upload(&self) -> bool {
        self.hosted_route()
            .is_some_and(|s| s.can_recover_sent_upload())
            && self
                .resume
                .as_ref()
                .and_then(|r| r["interrupted_upload"].as_bool())
                == Some(true)
    }
    /// Whether the runner's `terminal` sends this job back to the queue instead
    /// of ending it. The terminal must prove that nothing started. A restart of
    /// ck-motor cut the upload itself, so it always recovers. An upload cut
    /// while ck-motor kept running recovers a limited number of times, within
    /// the queue-wait budget. A cancelled job never goes back to the queue.
    pub(crate) fn rebooks_cut_upload(&self, terminal: &TerminalRecord, now: u64) -> bool {
        let Some(route) = self
            .hosted_route_ref()
            .filter(|route| route.interrupted_upload(terminal))
        else {
            return false;
        };
        if route.upload_cut_by_cancel(terminal, self.pending_cancel) {
            return false;
        }
        if route.run_delivery == crate::hosted::RunDelivery::RecoveredSent {
            return true;
        }
        let Some(resume) = &self.resume else {
            return false;
        };
        route.upload_rebooks.unwrap_or(0) < MAX_UPLOAD_REBOOKS
            && !resume["capture"].is_null()
            && resume["submitted_at_ms"].as_u64().is_some_and(|submitted| {
                now.saturating_sub(submitted) < self.queue_wait_limit_s.saturating_mul(1000)
            })
    }
    /// Whether this job still waits or runs, as far as the store knows.
    pub(crate) fn is_open(&self) -> bool {
        self.local_terminal.is_none()
            && self.remote_terminal.is_none()
            && self.terminal_observed_at_ms.is_none()
            && self.hosted.as_ref().is_none_or(|hosted| {
                // Settlement after restart may finish before health can
                // record the refusal for a command that was never sent.
                hosted.terminal.is_none()
                    && (!hosted.finish_done
                        || self.interrupted_upload()
                        || (!hosted.run_sent() && self.build_server_job_id.is_none()))
            })
    }
    pub(crate) fn hosted_complete(&self) -> bool {
        self.hosted_route().is_some() && self.hosted_booking_complete()
    }
    pub(crate) fn hosted_cancel_complete(&self) -> bool {
        self.hosted_route().is_some_and(|state| {
            state.has_real_terminal()
                && (state.finish_done || state.billing != crate::BillingStatus::Pending)
        })
    }
    pub(crate) fn platform(&self) -> Option<Platform> {
        let lease = self
            .hosted
            .as_ref()
            .filter(|_| self.build_server_job_id.is_none())
            .and_then(|route| route.lease_request.as_ref());
        match lease.map(|lease| lease.platform.as_str()) {
            Some("windows-x64") => Some(Platform::Windows),
            Some("macos-arm64") => Some(Platform::Macos),
            Some("linux-x64") => Some(Platform::Linux),
            _ => self
                .resume
                .as_ref()
                .and_then(|resume| resume["request"]["platform"].as_str())
                .and_then(|platform| match platform {
                    "windows" => Some(Platform::Windows),
                    "macos" => Some(Platform::Macos),
                    "linux" => Some(Platform::Linux),
                    _ => None,
                })
                .or_else(|| {
                    self.submission
                        .as_ref()?
                        .accepted
                        .as_ref()?
                        .platform
                        .clone()
                }),
        }
    }

    pub(crate) fn retired_direct_windows(&self) -> bool {
        (self.hosted.is_none() || self.build_server_job_id.is_some())
            && (self.direct_run_committed.is_some() || self.platform() == Some(Platform::Windows))
    }

    fn record_placement_terminal(&mut self, terminal: TerminalRecord) {
        self.resume = None;
        self.local_terminal = Some(terminal);
        self.pending_cancel = false;
        self.terminal_observed_at_ms.get_or_insert_with(now_ms);
    }
    /// A job resubmitted to the build server retains its old hosted booking for
    /// cleanup. Pending cancellation belongs to the replacement command, not
    /// that booking.
    pub(crate) fn hosted_booking_complete(&self) -> bool {
        self.hosted.as_ref().is_none_or(|state| {
            state.settlement_done() && (self.hosted_route().is_none() || !self.pending_cancel)
        })
    }
    pub(crate) fn health_retired(&self) -> bool {
        self.local_terminal.as_ref().is_some_and(|terminal| {
            matches!(
                terminal.outcome,
                Outcome::OutcomeUnknown | Outcome::RefusedBeforeStart { .. }
            ) && terminal
                .refusal_detail
                .as_deref()
                .is_some_and(|detail| detail.starts_with("health_retired: "))
        })
    }
    fn settled_before_run(&self) -> bool {
        self.build_server_job_id.is_none()
            && self
                .hosted
                .as_ref()
                .is_some_and(|hosted| hosted.finish_done && hosted.run_proven_unsent())
    }
    fn needs_unstarted_hosted_terminal(&self) -> bool {
        let terminals = [
            self.local_terminal.as_ref(),
            self.remote_terminal.as_ref(),
            self.hosted.as_ref().and_then(|s| s.terminal.as_ref()),
        ];
        self.resume.is_none()
            && self.build_server_job_id.is_none()
            && self.hosted.as_ref().is_some_and(|s| s.run_proven_unsent())
            && (self.settled_before_run() || terminals.iter().any(Option::is_some))
            && terminals.into_iter().flatten().all(|terminal| {
                matches!(
                    terminal.outcome,
                    Outcome::OutcomeUnknown | Outcome::HistoryExpired
                )
            })
    }
    fn record_unstarted_hosted_terminal(&mut self, id: Uuid, now: u64) {
        if !self.needs_unstarted_hosted_terminal() {
            return;
        }
        // Run is journaled before sending its frame. Once the submission ends,
        // an explicit false proves nothing ran, even if broker settlement fails.
        let terminal = TerminalRecord::new(
            id,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::LostToRestart,
            },
            0,
            0,
            0,
        )
        .with_ran(Ran::None)
        .with_refusal_detail("never started: the hosted submission ended before Run was sent; the saved run request is missing");
        let hosted = self.hosted.as_mut().unwrap();
        hosted.terminal = Some(terminal.clone());
        hosted.hosted_no_fallback = true;
        // A released booking never reports usage. Pending would make every
        // status read follow the job again and print "billed: pending".
        if hosted.billing == crate::BillingStatus::Pending {
            hosted.billing = crate::BillingStatus::Unavailable;
        }
        if self.remote_terminal.is_some() {
            self.remote_terminal = Some(terminal.clone());
        }
        self.local_terminal = Some(terminal);
        self.resume = None;
        self.terminal_observed_at_ms.get_or_insert(now);
        self.retain_until_ms = Some(
            self.retain_until_ms
                .unwrap_or_default()
                .max(now.saturating_add(RETENTION_MS)),
        );
    }
    fn retention_expired(&self, now: u64) -> bool {
        if self.terminal_observed_at_ms.is_some()
            || self.terminal_delivered_at_ms.is_some()
            || self.local_terminal.is_some()
            || self.remote_terminal.is_some()
            || self
                .hosted_route_ref()
                .is_some_and(|route| route.has_real_terminal())
        {
            return self.retain_until_ms.is_some_and(|until| now >= until);
        }
        // A timeout-free job can still be running after the caller's retention
        // deadline. Forgetting its submission key could start a second run.
        if self.health_deadline_ms == Some(u64::MAX) {
            return false;
        }
        self.retain_until_ms
            .or_else(|| self.retention_from_submission())
            .is_some_and(|until| now.saturating_sub(until) > STALE_GRACE_MS)
    }
    fn retention_from_submission(&self) -> Option<u64> {
        let from_resume = self.resume.as_ref().and_then(|resume| {
            let submitted = resume["submitted_at_ms"].as_u64()?;
            let timeout = resume["request"]["timeout"].as_u64()?;
            Some(
                submitted.saturating_add(
                    timeout
                        .saturating_add(self.queue_wait_limit_s)
                        .saturating_mul(1000),
                ),
            )
        });
        // Starting clears the saved request. The health deadline still carries
        // the execution and queue budgets, plus a small allowance for setup.
        from_resume
            .or(self.health_deadline_ms)
            .map(|deadline| deadline.saturating_add(RETENTION_MS))
    }
    /// For a job sent to the build server because the broker answered
    /// `no_host_fits`, the `max_vcpus` that answer named (inner None when it
    /// named none). Outer None for every other job.
    pub(crate) fn no_host_fits_max_vcpus(&self) -> Option<Option<u64>> {
        (self.routed_direct_reason.as_deref() == Some(NO_HOST_FITS))
            .then_some(self.routed_direct_hosted_max_vcpus)
    }
    fn lacks_newer_fields(&self) -> bool {
        self.resume.is_none()
            && self.hosted.is_none()
            && self.return_result.is_none()
            && self.return_cwd.is_none()
            && self.return_requested.is_none()
            && self.return_cap_bytes.is_none()
            && self.direct_secret_hash.is_none()
            && self.health_deadline_ms.is_none()
            && self.remote_terminal.is_none()
            && !self.gate_job
            && self.runner_instance.is_none()
            && self.direct_run_committed.is_none()
            && self.attribution.is_none()
            && self.terminal_observed_at_ms.is_none()
            && self.terminal_delivered_at_ms.is_none()
            && self.retain_until_ms.is_none()
            && self.workspace_key.is_none()
            && self.build_server_job_id.is_none()
            && self.routed_direct_reason.is_none()
            && self.routed_direct_hosted_max_vcpus.is_none()
            && self.inputs_captured.is_none()
    }

    fn legacy_expired(&self, id: Uuid, now: u64) -> bool {
        // Legacy shapes predate terminal tracking; the later of the two also
        // carries runner_instance, so that field alone doesn't exclude it.
        self.legacy_shape
            && Job {
                runner_instance: None,
                ..self.clone()
            }
            .lacks_newer_fields()
            && id.get_version_num() == 7
            && id.get_timestamp().is_some_and(|timestamp| {
                let (seconds, nanos) = timestamp.to_unix();
                let minted = seconds * 1000 + u64::from(nanos) / 1_000_000;
                now.checked_sub(minted)
                    .is_some_and(|age| age >= LEGACY_RETENTION_MS)
            })
    }

    /// The hosted route that governs this job, if any. A resubmitted spill
    /// keeps its route record, but the job now runs on the build server, so it
    /// is no longer routed hosted. The record stays because an older ck-motor
    /// reading this store would otherwise attach to the withdrawn tombstone and
    /// report "refused, never ran" for a job that may be running; with the
    /// record it reports the hosted outcome as unknown instead.
    pub(crate) fn hosted_route(&self) -> Option<crate::hosted::HostedJobState> {
        self.hosted_route_ref().cloned()
    }

    pub(crate) fn hosted_route_ref(&self) -> Option<&crate::hosted::HostedJobState> {
        self.hosted
            .as_ref()
            .filter(|_| self.build_server_job_id.is_none())
    }

    pub(crate) fn hides_hosted_names(&self) -> bool {
        self.hosted_route_ref().is_some_and(|route| {
            crate::hosted::fixed_vm(self.platform().as_ref())
                && route
                    .placement
                    .as_ref()
                    .is_none_or(|p| !p.host.starts_with("boat:"))
        })
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub(crate) struct JobAttribution {
    pub session: String,
    pub preset: Option<String>,
    pub scope_ref: String,
    pub scope_epoch: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct State {
    #[serde(deserialize_with = "deserialize_jobs")]
    jobs: BTreeMap<Uuid, Arc<Job>>,
    snapshots: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    snapshot_used_at_ms: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    verified_tips: BTreeMap<String, VerifiedTip>,
    #[serde(skip)]
    active_jobs: BTreeMap<Uuid, usize>,
}

fn deserialize_jobs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<Uuid, Arc<Job>>, D::Error> {
    // Inspect the stored keys, not just deserialized defaults: a newer field
    // explicitly set to null or false still excludes a record from migration.
    struct StoredJob(Job);
    impl<'de> Deserialize<'de> for StoredJob {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let value = serde_json::Value::deserialize(deserializer)?;
            // Records written before terminal tracking existed come in two
            // shapes: the original three keys, and the same three plus a
            // runner_instance name (added with Windows routing). Current ck-motor
            // always writes retain_until_ms and workspace_key, so it never
            // produces either shape.
            let legacy_shape = value.as_object().is_some_and(|fields| {
                let base = ["local_terminal", "pending_cancel", "queue_wait_limit_s"];
                base.iter().all(|key| fields.contains_key(*key))
                    && (fields.len() == 3
                        || (fields.len() == 4
                            && fields.get("runner_instance").is_some_and(|v| v.is_string())))
            });
            let mut job: Job = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            job.legacy_shape = legacy_shape;
            // Default-valued newer fields disappear on serialization. Keep a
            // retention marker so a rewrite cannot turn a newer record into a
            // three-field legacy record eligible for the age-only migration.
            if !legacy_shape && job.lacks_newer_fields() {
                job.retain_until_ms = Some(now_ms().saturating_add(RETENTION_MS));
            }
            Ok(Self(job))
        }
    }
    BTreeMap::<Uuid, StoredJob>::deserialize(deserializer).map(|jobs| {
        jobs.into_iter()
            .map(|(id, job)| (id, Arc::new(job.0)))
            .collect()
    })
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VerifiedTip {
    pub remote_url: String,
    pub branch: String,
    pub commit: String,
    pub verified_at_ms: u64,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct VerificationKey {
    pub repository: String,
    pub remote_url: String,
    pub branch: String,
    pub commit: String,
}

impl VerifiedTip {
    fn fresh(&self, now: u64) -> bool {
        now >= self.verified_at_ms && now - self.verified_at_ms < RETENTION_MS
    }
}

impl State {
    fn prune(&mut self, now: u64) -> bool {
        let before = (
            self.jobs.len(),
            self.snapshots.len(),
            self.snapshot_used_at_ms.len(),
            self.verified_tips.len(),
        );
        self.verified_tips.retain(|_, tip| tip.fresh(now));
        while self.verified_tips.len() > MAX_VERIFIED_TIPS {
            let oldest = self
                .verified_tips
                .iter()
                .min_by_key(|(_, tip)| tip.verified_at_ms)
                .map(|(key, _)| key.clone())
                .unwrap();
            self.verified_tips.remove(&oldest);
        }
        self.jobs.retain(|id, job| {
            self.active_jobs.contains_key(id)
                || job.pending_cancel
                || job.hosted.as_ref().is_some_and(|s| s.needs_cleanup())
                || (!job.retention_expired(now) && !job.legacy_expired(*id, now))
        });
        // Legacy cache entries get a full horizon on first load. Snapshot entries
        // are transfer hints, but keep those named by retained jobs as well.
        self.snapshots.retain(|key, _| {
            let used = self.snapshot_used_at_ms.entry(key.clone()).or_insert(now);
            used.saturating_add(RETENTION_MS) > now
                || self
                    .jobs
                    .values()
                    .any(|job| job.workspace_key.as_ref() == Some(key))
        });
        self.snapshot_used_at_ms
            .retain(|key, _| self.snapshots.contains_key(key));
        before
            != (
                self.jobs.len(),
                self.snapshots.len(),
                self.snapshot_used_at_ms.len(),
                self.verified_tips.len(),
            )
    }
}

type SettlementLocks = Mutex<BTreeMap<(Uuid, bool), Weak<tokio::sync::Mutex<()>>>>;

/// Atomic, fsynced module storage next to the daemon's delivered store path.
/// One process owns the lease; cancel intent is durable before a network attempt.
pub(crate) struct Storage {
    root: PathBuf,
    pub(crate) hosted_salt: crate::hosted_salt::HostedSalt,
    state: Arc<Mutex<State>>,
    history: Arc<Mutex<history::History>>,
    persistence: Arc<compaction::Persistence>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    tip_checks: Mutex<BTreeMap<String, Weak<Mutex<()>>>>,
    failed_tips: Mutex<BTreeMap<VerificationKey, Instant>>,
    finish_locks: SettlementLocks,
    // Fields drop after `Drop for Storage` returns, so the lease is released
    // only once the compactor is joined and the final checkpoint is written.
    _lease: StoreLease,
    #[cfg(test)]
    write_count: std::sync::atomic::AtomicUsize,
}

/// The locked `lease` file that makes one process the store's only writer.
///
/// The lock belongs to the open file description, not to this descriptor.
/// A child forked by any thread of this process shares that description until
/// it execs (close-on-exec only acts at exec), and closing our descriptor
/// leaves the lock held for as long as such a child lives. Unlocking
/// explicitly releases it for the whole description, so a dropped store's
/// lease is free at once regardless of what other threads have forked.
struct StoreLease(File);
impl Drop for StoreLease {
    fn drop(&mut self) {
        if let Err(error) = FileExt::unlock(&self.0) {
            tracing::warn!(%error, "storage lease unlock failed; it is released when the file closes");
        }
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            tracing::error!(%error, root = %self.root.display(), "storage shutdown checkpoint failed; run ck-motor store-checkpoint before rollback");
        }
    }
}

pub(crate) struct JobLease {
    storage: Arc<Storage>,
    id: Uuid,
}
impl Drop for JobLease {
    fn drop(&mut self) {
        let mut state = self.storage.state.lock().unwrap();
        if let Some(count) = state.active_jobs.get_mut(&self.id) {
            *count -= 1;
            if *count == 0 {
                state.active_jobs.remove(&self.id);
            }
        }
    }
}

impl Storage {
    pub(crate) async fn lock_finish(&self, id: Uuid) -> tokio::sync::OwnedMutexGuard<()> {
        self.lock_settlement(id, false).await
    }

    pub(crate) async fn lock_pending_releases(&self, id: Uuid) -> tokio::sync::OwnedMutexGuard<()> {
        self.lock_settlement(id, true).await
    }

    async fn lock_settlement(&self, id: Uuid, releases: bool) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.finish_locks.lock().unwrap();
            locks.retain(|_, lock| lock.strong_count() > 0);
            let key = (id, releases);
            let lock = locks.get(&key).and_then(Weak::upgrade).unwrap_or_default();
            locks.insert(key, Arc::downgrade(&lock));
            lock
        };
        lock.lock_owned().await
    }

    pub(crate) fn unsettled_hosted(&self) -> Vec<Uuid> {
        self.state
            .lock()
            .unwrap()
            .jobs
            .iter()
            .filter_map(|(id, job)| {
                job.hosted
                    .as_ref()
                    .filter(|s| {
                        !s.pending_releases.is_empty()
                            || (s.booked_or_attempted() || s.lease_request.is_some())
                                && !job.hosted_booking_complete()
                    })
                    .map(|_| *id)
            })
            .collect()
    }

    pub(crate) fn shutdown(&self) -> io::Result<()> {
        // Freeze mutation before exporting; the lease outlives both the worker
        // and the final checkpoint, including when shutdown is called twice.
        {
            let _state = self.state.lock().unwrap();
            self.persistence.stop();
        }
        if let Some(worker) = self.worker.lock().unwrap().take() {
            worker
                .join()
                .map_err(|_| io::Error::other("storage compactor panicked"))?;
        }
        self.persistence.checkpoint(&self.state)
    }
    pub(crate) fn pending_hosted_cancels(&self) -> Vec<Uuid> {
        self.state
            .lock()
            .unwrap()
            .jobs
            .iter()
            .filter_map(|(id, job)| {
                (job.pending_cancel && job.hosted_route().is_some()).then_some(*id)
            })
            .collect()
    }
    pub fn return_result(&self, result: ReturnResult) -> io::Result<()> {
        let id = result.job_id;
        self.update(|state| {
            Arc::make_mut(state.jobs.entry(id).or_default()).return_result = Some(result);
        })
    }
    pub(crate) fn return_cwd(&self, id: Uuid, cwd: String) -> io::Result<()> {
        self.update(|state| {
            Arc::make_mut(state.jobs.entry(id).or_default()).return_cwd = Some(cwd);
        })
    }
    pub(crate) fn return_requested(&self, id: Uuid, paths: Vec<String>) -> io::Result<()> {
        self.update(|state| {
            Arc::make_mut(state.jobs.entry(id).or_default()).return_requested = Some(paths);
        })
    }

    pub(crate) fn return_cap(&self, id: Uuid, cap: u64) -> io::Result<()> {
        self.update(|state| {
            Arc::make_mut(state.jobs.entry(id).or_default()).return_cap_bytes = Some(cap);
        })
    }
    pub(crate) fn hosted_update(
        &self,
        id: Uuid,
        f: impl FnOnce(&mut crate::hosted::HostedJobState),
    ) -> io::Result<()> {
        self.update(|s| {
            if let Some(job) = s.jobs.get_mut(&id) {
                let job = Arc::make_mut(job);
                let on_hosted_route = job.hosted_route().is_some();
                if let Some(state) = job.hosted.as_mut() {
                    f(state);
                    if on_hosted_route
                        && (state.started_at_ms.is_some() || state.terminal.is_some())
                    {
                        job.resume = None;
                    }
                }
            }
        })
    }
    pub(crate) fn hosted_rebook(
        &self,
        id: Uuid,
        refused_run: bool,
        f: impl FnOnce(&mut crate::hosted::HostedJobState),
    ) -> io::Result<()> {
        self.update(|s| {
            let job = Arc::make_mut(s.jobs.get_mut(&id).expect("booking exists"));
            f(job.hosted.as_mut().expect("hosted booking exists"));
            if refused_run {
                // The refusal proves this Run did not reach admission. Clear
                // the keyed send marker in the same write as the new booking.
                if let Some(record) = job.submission.as_mut() {
                    record.run_sent = false;
                }
            }
            if let Some(resume) = job
                .resume
                .as_mut()
                .and_then(serde_json::Value::as_object_mut)
            {
                resume.remove("interrupted_upload");
            }
        })
    }
    /// Publish completed settlement and its never-started outcome together.
    /// Placement retries leave `retire_unstarted` false because they can still send Run.
    pub(crate) fn hosted_settlement_update(
        &self,
        id: Uuid,
        retire_unstarted: bool,
        f: impl FnOnce(&mut crate::hosted::HostedJobState),
    ) -> io::Result<()> {
        self.update(|s| {
            if let Some(job) = s.jobs.get_mut(&id) {
                let job = Arc::make_mut(job);
                if let Some(hosted) = job.hosted.as_mut() {
                    f(hosted);
                }
                if retire_unstarted && job.needs_unstarted_hosted_terminal() {
                    job.record_unstarted_hosted_terminal(id, now_ms());
                }
            }
        })
    }
    pub(crate) fn record_hosted_settlement_terminal(&self, id: Uuid) -> io::Result<()> {
        self.update_when(
            |s| {
                s.jobs
                    .get(&id)
                    .is_some_and(|job| job.needs_unstarted_hosted_terminal())
            },
            |s| {
                if let Some(job) = s.jobs.get_mut(&id) {
                    Arc::make_mut(job).record_unstarted_hosted_terminal(id, now_ms());
                }
            },
        )
    }
    pub(crate) fn confirm_hosted_ended_before_run(&self, id: Uuid) -> io::Result<bool> {
        let mut confirmed = false;
        self.update_when(
            |s| {
                s.jobs.get(&id).is_some_and(|job| {
                    job.build_server_job_id.is_none()
                        && job.hosted.as_ref().is_some_and(|s| s.run_proven_unsent())
                })
            },
            |s| {
                let job = Arc::make_mut(s.jobs.get_mut(&id).unwrap());
                job.hosted.as_mut().unwrap().finish_done = true;
                job.record_unstarted_hosted_terminal(id, now_ms());
                confirmed = true;
            },
        )?;
        Ok(confirmed)
    }
    /// Resolve the destination ID without changing the caller's stored job.
    /// A bounced spill uses its build-server mapping; a hosted retry uses the
    /// current lease body. Windows retries use the same mapping so status,
    /// cancel and attach keep reaching the latest destination after a restart.
    pub(crate) fn runner_id(&self, id: Uuid) -> Uuid {
        self.job(id).map_or(id, |job| {
            job.build_server_job_id
                .unwrap_or_else(|| job.hosted.as_ref().map_or(id, |route| route.runner_id(id)))
        })
    }
    pub(crate) fn has_live_stream(&self, id: Uuid) -> bool {
        self.state.lock().unwrap().active_jobs.contains_key(&id)
    }
    pub(crate) fn health_jobs(&self) -> Vec<(Uuid, Job)> {
        self.state
            .lock()
            .unwrap()
            .jobs
            .iter()
            .filter(|(_, job)| job.is_open())
            .map(|(id, job)| (*id, job.as_ref().clone()))
            .collect()
    }
    pub(crate) fn hosted_route(
        &self,
        id: Uuid,
        route: crate::hosted::HostedJobState,
    ) -> io::Result<()> {
        self.update(|s| {
            Arc::make_mut(s.jobs.entry(id).or_default()).hosted = Some(route);
        })
    }
    pub fn open(root: &Path) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        Self::open_leased(root, journal::open)
    }
    pub fn open_for_checkpoint(root: &Path) -> io::Result<Self> {
        // Don't leave a lease file in an unrelated or incomplete directory.
        // Check for the file again under the lease before replay.
        if !root.join("state.json").try_exists()? {
            return Err(journal::missing_checkpoint());
        }
        Self::open_leased(root, journal::open_existing)
    }
    fn open_leased(
        root: &Path,
        open_journal: impl FnOnce(
            &Path,
            &Arc<journal::Metrics>,
        ) -> io::Result<(State, journal::Backend)>,
    ) -> io::Result<Self> {
        let lease = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("lease"))?;
        lease.try_lock_exclusive().map_err(|error| {
            if crate::local_files::is_locked(&error) {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "module storage lease is held by another process",
                )
            } else {
                error
            }
        })?;
        let lease = StoreLease(lease);
        let metrics = Arc::new(journal::Metrics::default());
        let (state, backend) = open_journal(root, &metrics)?;
        let history = Arc::new(Mutex::new(history::History::open(root, &state, now_ms())));
        let state = Arc::new(Mutex::new(state));
        let persistence = Arc::new(compaction::Persistence::new(root, backend, metrics));
        let worker = compaction::start(state.clone(), persistence.clone(), history.clone())?;
        let storage = Self {
            root: root.into(),
            hosted_salt: crate::hosted_salt::HostedSalt::new(root),
            state,
            history,
            persistence,
            worker: Mutex::new(Some(worker)),
            tip_checks: Mutex::new(BTreeMap::new()),
            failed_tips: Mutex::new(BTreeMap::new()),
            finish_locks: Mutex::new(BTreeMap::new()),
            _lease: lease,
            #[cfg(test)]
            write_count: std::sync::atomic::AtomicUsize::new(0),
        };
        // Older daemons could omit a never-started terminal or synthesize an
        // unknown one from a released or forgotten booking. Restore the no-Run
        // evidence before pruning or reattach, without replacing real outcomes.
        // Unsettled bookings still need broker recovery; a terminal alone does
        // not prove that the broker released the lease.
        storage.update_when(
            |s| {
                s.jobs
                    .values()
                    .any(|job| job.needs_unstarted_hosted_terminal())
            },
            |s| {
                let now = now_ms();
                for (id, job) in &mut s.jobs {
                    if job.needs_unstarted_hosted_terminal() {
                        Arc::make_mut(job).record_unstarted_hosted_terminal(*id, now);
                    }
                }
            },
        )?;
        // Pruning belongs inside the transaction so its deletions enter the log.
        let needs_pruning = storage.state.lock().unwrap().clone().prune(now_ms());
        if needs_pruning {
            storage.update(|_| {})?;
        }
        Ok(storage)
    }
    fn update(&self, f: impl FnOnce(&mut State)) -> io::Result<()> {
        self.update_when(|_| true, f)
    }
    fn update_when(
        &self,
        needed: impl Fn(&State) -> bool,
        f: impl FnOnce(&mut State),
    ) -> io::Result<()> {
        self.update_with_host_expiry(needed, f, None)
    }
    fn update_with_host_expiry(
        &self,
        needed: impl Fn(&State) -> bool,
        f: impl FnOnce(&mut State),
        expired_hosted: Option<Uuid>,
    ) -> io::Result<()> {
        let mut state = loop {
            let state = self.state.lock().unwrap();
            self.persistence.check_running()?;
            if !needed(&state) {
                return Ok(());
            }
            if self.persistence.has_room() {
                break state;
            }
            drop(state);
            self.persistence.wait_for_compaction()?;
        };
        let mut next = state.clone();
        f(&mut next);
        let now = now_ms();
        let pruned = next.prune(now);
        self.persistence.append(&state, &next)?;
        // History is best effort, and must never get ahead of the job journal.
        // Keep the writer lock so another observer of the same job terminal
        // cannot race the first history append.
        let mut history = self.history.lock().unwrap();
        for (id, job) in &next.jobs {
            let before = state.jobs.get(id);
            if expired_hosted != Some(*id) && before.is_some_and(|old| Arc::ptr_eq(old, job)) {
                continue;
            }
            let terminal = history::final_terminal(job).or_else(|| {
                (expired_hosted == Some(*id))
                    .then(|| history::hosted_terminal(job))
                    .flatten()
            });
            if let Some(terminal) = terminal {
                if before
                    .and_then(|old| history::final_terminal(old))
                    .is_none()
                {
                    history.finish(*id, job, terminal, now);
                }
            }
        }
        // If a job is pruned before an acknowledgment can be replaced by a
        // runner result, the stored placeholder is the only result left.
        if pruned {
            for (id, job) in &state.jobs {
                if !next.jobs.contains_key(id) && history::final_terminal(job).is_none() {
                    if let Some(terminal) = history::hosted_terminal(job) {
                        history.finish(*id, job, terminal, now);
                    }
                }
            }
        }
        drop(history);
        #[cfg(test)]
        self.write_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *state = next;
        drop(state);
        self.persistence.request_if_due();
        Ok(())
    }
    pub(crate) fn history_pending(&self, id: Uuid, pending: history::Pending) {
        self.history.lock().unwrap().save_pending(id, pending);
    }
    pub(crate) fn history_lease(
        &self,
        id: Uuid,
        placement: &motor_lease::Placement,
        memory_mib: u64,
    ) {
        self.history
            .lock()
            .unwrap()
            .lease(id, placement, memory_mib);
    }
    pub fn tip_check(&self, repository: &str) -> Arc<Mutex<()>> {
        let mut checks = self.tip_checks.lock().unwrap();
        checks.retain(|_, check| check.strong_count() > 0);
        if let Some(check) = checks.get(repository).and_then(Weak::upgrade) {
            return check;
        }
        let check = Arc::new(Mutex::new(()));
        checks.insert(repository.into(), Arc::downgrade(&check));
        check
    }
    pub fn verified_tip(&self, repository: &str) -> Option<VerifiedTip> {
        self.state
            .lock()
            .unwrap()
            .verified_tips
            .get(repository)
            .filter(|tip| tip.fresh(now_ms()))
            .cloned()
    }
    pub fn tip_failed_recently(&self, key: &VerificationKey, now: Instant) -> bool {
        let mut failed = self.failed_tips.lock().unwrap();
        failed.retain(|_, at| {
            now.checked_duration_since(*at)
                .is_some_and(|age| age < FAILED_TIP_TTL)
        });
        failed.contains_key(key)
    }
    pub fn tip_failed(&self, key: VerificationKey, now: Instant) {
        let mut failed = self.failed_tips.lock().unwrap();
        failed.insert(key, now);
        while failed.len() > MAX_FAILED_TIPS {
            let oldest = failed
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(key, _)| key.clone())
                .unwrap();
            failed.remove(&oldest);
        }
    }
    pub fn verify_tip(&self, repository: String, mut tip: VerifiedTip) -> io::Result<()> {
        tip.verified_at_ms = now_ms();
        self.update(|state| {
            state.verified_tips.insert(repository, tip);
        })
    }
    pub fn job(&self, id: Uuid) -> Option<Job> {
        self.state
            .lock()
            .unwrap()
            .jobs
            .get(&id)
            .map(|job| job.as_ref().clone())
    }
    /// Whether a cancel for this job is recorded and not yet acknowledged. An
    /// upload asks before every piece, so this reads the flag without copying the
    /// job.
    pub(crate) fn pending_cancel(&self, id: Uuid) -> bool {
        self.state
            .lock()
            .unwrap()
            .jobs
            .get(&id)
            .is_some_and(|job| job.pending_cancel)
    }
    pub(crate) fn jobs_starting_with(&self, prefix: &str) -> Vec<(Uuid, Job)> {
        self.state
            .lock()
            .unwrap()
            .jobs
            .iter()
            .filter(|(id, _)| id.to_string().starts_with(prefix))
            .map(|(id, job)| (*id, job.as_ref().clone()))
            .collect()
    }
    pub(crate) fn keyed_job(&self, principal: &str, key: &str) -> io::Result<Option<(Uuid, Job)>> {
        self.update(|_| {})?;
        Ok(self
            .state
            .lock()
            .unwrap()
            .jobs
            .iter()
            .find_map(|(id, job)| {
                job.submission
                    .as_ref()
                    .filter(|record| record.principal == principal && record.key == key)
                    .map(|_| (*id, job.as_ref().clone()))
            }))
    }
    pub(crate) fn record_submission(
        &self,
        id: Uuid,
        record: crate::motor::submission_key::KeyRecord,
    ) -> io::Result<()> {
        self.update(|state| {
            Arc::make_mut(state.jobs.entry(id).or_default()).submission = Some(record)
        })
    }
    pub(crate) fn save_resume(
        &self,
        id: Uuid,
        resume: Option<serde_json::Value>,
    ) -> io::Result<()> {
        self.update(|state| {
            Arc::make_mut(state.jobs.get_mut(&id).expect("submitted job exists")).resume = resume;
        })
    }
    /// Saves the proof that this job's upload was cut before the command
    /// started, so a crash before the new booking still recovers the job.
    pub(crate) fn save_interrupted_upload(&self, id: Uuid) -> io::Result<()> {
        self.update(|state| {
            let job = Arc::make_mut(state.jobs.get_mut(&id).expect("recovered job exists"));
            if !job.interrupted_upload() {
                if let Some(route) = job
                    .hosted
                    .as_mut()
                    .filter(|route| route.run_delivery == crate::hosted::RunDelivery::Sent)
                {
                    let count = route.upload_rebooks.unwrap_or(0);
                    route.upload_rebooks = Some(count.saturating_add(1));
                }
            }
            if let Some(resume) = job
                .resume
                .as_mut()
                .and_then(serde_json::Value::as_object_mut)
            {
                resume.insert("interrupted_upload".into(), true.into());
            }
        })
    }

    pub(crate) fn settle_restart(&self, id: Uuid, cause: &str) -> io::Result<TerminalRecord> {
        let refusal = TerminalRecord::new(
            id,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::LostToRestart,
            },
            0,
            0,
            0,
        )
        .with_refusal_detail(crate::motor::bounded_detail(cause.to_owned()));
        self.settle_never_started(id, refusal)
    }
    /// Ends a job that could not go back to the queue with the refusal its
    /// runner sent when the upload was cut.
    pub(crate) fn settle_cut_upload(
        &self,
        id: Uuid,
        refusal: TerminalRecord,
    ) -> io::Result<TerminalRecord> {
        let terminal = self.settle_never_started(id, refusal)?;
        if let Outcome::RefusedBeforeStart { reason } = &terminal.outcome {
            let code =
                crate::hosted::runner_refusal_code(reason, terminal.refusal_detail.as_deref());
            self.hosted_update(id, |route| route.hosted_code = Some(code))?;
        }
        Ok(terminal)
    }
    pub(crate) fn settle_never_started(
        &self,
        id: Uuid,
        refusal: TerminalRecord,
    ) -> io::Result<TerminalRecord> {
        let mut result = None;
        self.update(|state| {
            let job = Arc::make_mut(state.jobs.get_mut(&id).expect("recovered job exists"));
            let terminal = if job.pending_cancel {
                TerminalRecord::new(id, Outcome::Cancelled, 0, 0, 0)
            } else {
                refusal
            }
            .with_ran(Ran::None);
            if let Some(route) = job.hosted.as_mut() {
                route.terminal = Some(terminal.clone());
                route.hosted_no_fallback = true;
                if !route.booked_or_attempted() {
                    route.finish_done = true;
                    route.billing = crate::BillingStatus::Unavailable;
                }
            }
            job.record_placement_terminal(terminal.clone());
            result = Some(terminal);
        })?;
        Ok(result.expect("terminal persisted"))
    }
    pub(crate) fn started(&self, id: Uuid, hosted: bool, at_ms: u64) -> io::Result<()> {
        self.history.lock().unwrap().started(id, at_ms);
        self.update_when(
            |state| {
                state.jobs.get(&id).is_some_and(|job| {
                    job.resume.is_some()
                        || (hosted
                            && job
                                .hosted
                                .as_ref()
                                .is_some_and(|s| s.started_at_ms.is_none()))
                })
            },
            |state| {
                let job = Arc::make_mut(state.jobs.get_mut(&id).unwrap());
                if let Some(route) = job.hosted.as_mut().filter(|_| hosted) {
                    route.started_at_ms.get_or_insert(at_ms);
                }
                job.resume = None;
            },
        )
    }
    /// Records that a Run frame is about to be sent. `hosted` says whether it
    /// goes to the job's hosted route: a spilled job that came back to the build
    /// server keeps its hosted record, and marking that record as sent would make
    /// hosted settlement treat the build-server run as a hosted one.
    #[cfg(test)]
    pub(crate) fn run_sent(&self, id: Uuid, hosted: bool) -> io::Result<()> {
        self.commit_run(id, hosted, false).map(|_| ())
    }
    pub(crate) fn commit_run(&self, id: Uuid, hosted: bool, cancel_wins: bool) -> io::Result<bool> {
        let mut committed = false;
        self.update_when(
            |state| !cancel_wins || state.jobs.get(&id).is_some_and(|job| !job.pending_cancel),
            |state| {
                let job = Arc::make_mut(state.jobs.entry(id).or_default());
                if let Some(route) = job.hosted.as_mut().filter(|_| hosted) {
                    route.mark_run_sent();
                }
                if let Some(record) = job.submission.as_mut() {
                    record.run_sent = true;
                }
                committed = true;
            },
        )?;
        Ok(committed)
    }
    pub(crate) fn submission_accepted(
        &self,
        id: Uuid,
        accepted: motor_protocol::Accepted,
    ) -> io::Result<()> {
        self.update(|state| {
            if let Some(record) = state
                .jobs
                .get_mut(&id)
                .and_then(|job| Arc::make_mut(job).submission.as_mut())
            {
                record.accepted = Some(accepted);
            }
        })
    }
    #[cfg(test)]
    pub fn set_direct_secret_hash(&self, id: Uuid, hash: [u8; 32]) -> io::Result<()> {
        self.update(|state| {
            Arc::make_mut(state.jobs.entry(id).or_default()).direct_secret_hash = Some(hash);
        })
    }
    pub fn direct_authorized(&self, id: Uuid, secret: Option<&str>) -> bool {
        let hash = self
            .state
            .lock()
            .unwrap()
            .jobs
            .get(&id)
            .and_then(|job| job.direct_secret_hash);
        crate::direct_secret::matches(hash, secret)
    }
    pub fn lease_job(self: &Arc<Self>, id: Uuid) -> JobLease {
        *self
            .state
            .lock()
            .unwrap()
            .active_jobs
            .entry(id)
            .or_default() += 1;
        JobLease {
            storage: self.clone(),
            id,
        }
    }
    pub fn retain_job(&self, id: Uuid, key: Option<String>) -> io::Result<()> {
        self.retain_job_at(id, key, now_ms())
    }
    fn retain_job_at(&self, id: Uuid, key: Option<String>, now: u64) -> io::Result<()> {
        // Round up so even a skipped renewal has a durable deadline at least
        // one full retention horizon after this access, including after a crash.
        let until = now
            .saturating_add(RETENTION_MS)
            .div_ceil(RETENTION_RENEWAL_MS)
            .saturating_mul(RETENTION_RENEWAL_MS);
        self.update_when(
            |s| {
                s.jobs.get(&id).is_some_and(|job| {
                    job.retain_until_ms.is_none_or(|saved| saved < until)
                        || key
                            .as_ref()
                            .is_some_and(|key| job.workspace_key.as_ref() != Some(key))
                })
            },
            |s| {
                let job = Arc::make_mut(s.jobs.get_mut(&id).unwrap());
                job.retain_until_ms = Some(job.retain_until_ms.unwrap_or_default().max(until));
                if key.is_some() {
                    job.workspace_key = key.clone();
                }
            },
        )
    }
    pub fn terminal_observed(&self, id: Uuid) -> io::Result<()> {
        self.terminal_observed_with_host_expiry(id, false)
    }
    pub(crate) fn terminal_observed_with_host_expiry(
        &self,
        id: Uuid,
        host_expired: bool,
    ) -> io::Result<()> {
        self.update_with_host_expiry(
            |_| true,
            |s| {
                Arc::make_mut(s.jobs.entry(id).or_default())
                    .terminal_observed_at_ms
                    .get_or_insert(now_ms());
            },
            host_expired.then_some(id),
        )
    }
    pub(crate) fn record_expired_hosted_history(&self, id: Uuid) -> io::Result<()> {
        self.update_with_host_expiry(
            |state| {
                state
                    .jobs
                    .get(&id)
                    .is_some_and(|job| history::hosted_terminal(job).is_some())
            },
            |_| {},
            Some(id),
        )
    }
    pub fn terminal_delivered(&self, id: Uuid) -> io::Result<()> {
        self.update(|s| {
            if let Some(job) = s
                .jobs
                .get_mut(&id)
                .filter(|job| job.terminal_observed_at_ms.is_some() || job.local_terminal.is_some())
            {
                let job = Arc::make_mut(job);
                let now = now_ms();
                job.terminal_observed_at_ms.get_or_insert(now);
                job.terminal_delivered_at_ms = Some(now);
                job.retain_until_ms = Some(
                    job.retain_until_ms
                        .unwrap_or_default()
                        .max(now.saturating_add(RETENTION_MS)),
                );
            }
        })
    }
    #[cfg(test)]
    pub fn create(
        &self,
        id: Uuid,
        wait: u64,
        attribution: Option<JobAttribution>,
        runner_instance: Option<String>,
        gate_job: bool,
    ) -> io::Result<()> {
        self.create_authorized(id, wait, attribution, runner_instance, gate_job, None)
    }
    pub fn create_authorized(
        &self,
        id: Uuid,
        wait: u64,
        attribution: Option<JobAttribution>,
        runner_instance: Option<String>,
        gate_job: bool,
        direct_secret_hash: Option<[u8; 32]>,
    ) -> io::Result<()> {
        self.update(|s| {
            s.jobs.entry(id).or_insert_with(|| {
                Arc::new(Job {
                    gate_job,
                    queue_wait_limit_s: wait,
                    attribution,
                    runner_instance,
                    direct_secret_hash,
                    ..Job::default()
                })
            });
        })
    }
    pub(crate) fn refused_authorized(
        &self,
        terminal: TerminalRecord,
        direct_secret_hash: Option<[u8; 32]>,
    ) -> io::Result<()> {
        // Publish the refusal and its ownership together, so a follow-up can
        // never mistake an unbound new job for a pre-cutover direct record.
        self.update(|s| {
            s.jobs.insert(
                terminal.job_id,
                Arc::new(Job {
                    gate_job: direct_secret_hash.is_some(),
                    direct_secret_hash,
                    local_terminal: Some(terminal),
                    terminal_observed_at_ms: Some(now_ms()),
                    ..Job::default()
                }),
            );
        })
    }
    pub(crate) fn cancel_acknowledged(&self, id: Uuid) -> io::Result<()> {
        self.cancel_acknowledged_with_owner(id, false)
    }

    pub(crate) fn cancel_acknowledged_with_owner(
        &self,
        id: Uuid,
        owner_live: bool,
    ) -> io::Result<()> {
        self.record_cancel_acknowledged(id, owner_live, false)
    }

    pub(crate) fn cancel_terminal_wait_expired(&self, id: Uuid) -> io::Result<()> {
        self.record_cancel_acknowledged(id, false, true)
    }

    fn record_cancel_acknowledged(
        &self,
        id: Uuid,
        owner_live: bool,
        wait_expired: bool,
    ) -> io::Result<()> {
        self.update(|s| {
            let streamed = !wait_expired && (owner_live || s.active_jobs.contains_key(&id));
            let job = Arc::make_mut(s.jobs.entry(id).or_default());
            // A real terminal may win the timeout race. Only the still-unresolved
            // acknowledgment permits settling without an execution result.
            if wait_expired
                && !job
                    .hosted_route()
                    .is_some_and(|state| state.awaiting_cancel_terminal())
            {
                return;
            }
            if job.build_server_job_id.is_none() {
                if let Some(hosted) = job.hosted.as_mut() {
                    if !hosted.finish_done && hosted.terminal.is_none() {
                        // The reply acknowledges queued, running and already-exited
                        // jobs alike. Only a real terminal can prove cancellation
                        // caused the command's outcome.
                        let mut terminal =
                            TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0)
                                .with_ran(Ran::Unknown("maybe".into()))
                                .with_refusal_detail(crate::hosted::CANCEL_ACKNOWLEDGED);
                        terminal.wall_ms = hosted.elapsed_ms();
                        hosted.terminal = Some(terminal);
                    }
                    // A new fallback on a live stream can still receive real
                    // terminal timing. An existing unknown terminal must remain
                    // unchanged, so retain its acknowledgment in the finish body
                    // even when an attach is active.
                    if (!streamed || !hosted.awaiting_cancel_terminal())
                        && !hosted.has_real_terminal()
                        && !hosted.finish_done
                        && hosted.pending_finish.is_none()
                        && hosted
                            .placement
                            .as_ref()
                            .is_some_and(|p| p.host.starts_with("boat:"))
                    {
                        // Booking settlement is known even when execution outcome
                        // is not. Retain its body separately from the caller's
                        // terminal, including one already delivered as unknown.
                        let terminal = hosted.terminal.as_ref().unwrap();
                        let mut finish = crate::hosted::placement::Finish::from_terminal(
                            terminal,
                            hosted.max_runtime_s.unwrap_or(0),
                        );
                        finish.outcome = "cancelled".into();
                        if finish.run_ms == 0 && matches!(terminal.outcome, Outcome::OutcomeUnknown)
                        {
                            finish.run_ms = hosted
                                .elapsed_ms()
                                .min(hosted.max_runtime_s.unwrap_or(0).saturating_mul(1000));
                        }
                        hosted.pending_finish = Some(finish);
                    }
                }
            }
            job.pending_cancel = false;
        })
    }

    pub fn cancel(&self, id: Uuid, pending: bool) -> io::Result<()> {
        self.update(|s| {
            let job = Arc::make_mut(s.jobs.entry(id).or_default());
            let completed = job.hosted_cancel_complete();
            job.pending_cancel = pending && !completed;
            if job.pending_cancel {
                job.retain_until_ms = Some(
                    job.retain_until_ms
                        .unwrap_or_default()
                        .max(now_ms().saturating_add(RETENTION_MS)),
                );
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn hosted_terminal(&self, id: Uuid, terminal: TerminalRecord) -> io::Result<()> {
        self.hosted_terminal_with_sequence(id, terminal, None)
    }

    pub(crate) fn hosted_terminal_with_sequence(
        &self,
        id: Uuid,
        terminal: TerminalRecord,
        replay_end_seq: Option<u64>,
    ) -> io::Result<()> {
        self.update(|state| {
            let Some(job) = state.jobs.get_mut(&id) else {
                return;
            };
            if job.hosted_route().is_none() {
                return;
            }
            let job = Arc::make_mut(job);
            let Some(hosted) = job.hosted.as_mut() else {
                return;
            };
            if let Some(end) = replay_end_seq {
                hosted.replay_end_seq = Some(end);
            }
            let terminal = hosted.received_terminal(terminal.clone(), job.pending_cancel);
            if !hosted.has_real_terminal() {
                hosted.terminal = Some(terminal.clone());
                hosted.observed_unknown_terminal =
                    matches!(terminal.outcome, Outcome::OutcomeUnknown);
                if !hosted.finish_done
                    && hosted.pending_finish.is_some()
                    && !matches!(terminal.outcome, Outcome::OutcomeUnknown)
                {
                    hosted.pending_finish = Some(crate::hosted::placement::Finish::from_terminal(
                        &terminal,
                        hosted.max_runtime_s.unwrap_or(0),
                    ));
                }
                if let Outcome::RefusedBeforeStart { reason } = &terminal.outcome {
                    hosted.hosted_no_fallback = true;
                    hosted.hosted_code = Some(crate::hosted::runner_refusal_code(
                        reason,
                        terminal.refusal_detail.as_deref(),
                    ));
                }
            }
            job.terminal_observed_at_ms.get_or_insert_with(now_ms);
            job.resume = None;
            if job.hosted_cancel_complete() {
                job.pending_cancel = false;
            }
        })
    }
    pub fn local_terminal(&self, t: TerminalRecord) -> io::Result<()> {
        let id = t.job_id;
        self.update(|s| {
            let job = Arc::make_mut(s.jobs.entry(id).or_default());
            job.local_terminal = Some(t);
            job.resume = None;
            job.terminal_observed_at_ms.get_or_insert(now_ms());
        })
    }
    pub(crate) fn remote_terminal(&self, terminal: TerminalRecord) -> io::Result<()> {
        self.update(|s| {
            let job = Arc::make_mut(s.jobs.entry(terminal.job_id).or_default());
            job.remote_terminal = Some(terminal);
            job.resume = None;
            job.terminal_observed_at_ms.get_or_insert(now_ms());
        })
    }
    pub(crate) fn health_deadline(&self, id: Uuid, timeout: Option<u64>) -> io::Result<()> {
        self.update(|s| {
            let job = Arc::make_mut(s.jobs.entry(id).or_default());
            job.health_deadline_ms = Some(timeout.map_or(u64::MAX, |timeout| {
                now_ms().saturating_add(
                    job.queue_wait_limit_s
                        .saturating_add(timeout)
                        .saturating_add(600)
                        .saturating_mul(1000),
                )
            }));
        })
    }
    pub(crate) fn retire_health_job(&self, id: Uuid, cause: &str, now: u64) -> io::Result<bool> {
        self.retire_abandoned_job(id, cause, now, false, false)
    }
    pub(crate) fn retire_unstarted_hosted_job(&self, id: Uuid, now: u64) -> io::Result<bool> {
        let mut retired = false;
        self.update(|s| {
            if s.active_jobs.contains_key(&id) {
                return;
            }
            let Some(job) = s.jobs.get_mut(&id) else {
                return;
            };
            if job.pending_cancel
                || job.build_server_job_id.is_some()
                || job.local_terminal.is_some()
                || job.remote_terminal.is_some()
            {
                return;
            }
            let job = Arc::make_mut(job);
            let Some(hosted) = job.hosted.as_mut() else {
                return;
            };
            if !hosted.run_proven_unsent() || hosted.terminal.is_some() {
                return;
            }
            // LostToRestart tells a caller that comes back that nothing ran and it
            // may resubmit fresh; RequestRejected would tell it not to retry.
            let terminal = TerminalRecord::new(
                id,
                Outcome::RefusedBeforeStart {
                    reason: RefusalReason::LostToRestart,
                },
                0,
                0,
                0,
            )
            .with_ran(Ran::None)
            .with_refusal_detail(if job.resume.is_some() {
                "health_retired: never started: the caller detached while it waited for a host"
            } else {
                "health_retired: never started: the saved run request is missing"
            });
            // `hosted.run_sent` is persisted before sending Run. With no submission
            // owner, an explicit false proves nothing ran, even if a lease reply was lost.
            // Leave attempted bookings for the usual release/never-ran finish.
            if !hosted.booked_or_attempted() {
                hosted.finish_done = true;
            }
            hosted.terminal = Some(terminal.clone());
            hosted.hosted_no_fallback = true;
            job.local_terminal = Some(terminal);
            job.resume = None;
            job.terminal_observed_at_ms = Some(now);
            job.retain_until_ms = Some(now.saturating_add(RETENTION_MS));
            retired = true;
        })?;
        Ok(retired)
    }
    pub(crate) fn retire_hosted_job(
        &self,
        id: Uuid,
        cause: &str,
        now: u64,
        broker_done: bool,
    ) -> io::Result<bool> {
        self.retire_abandoned_job(id, cause, now, true, broker_done)
    }
    fn retire_abandoned_job(
        &self,
        id: Uuid,
        cause: &str,
        now: u64,
        hosted: bool,
        broker_done: bool,
    ) -> io::Result<bool> {
        let mut retired = false;
        self.update(|s| {
            if s.active_jobs.contains_key(&id) && !hosted {
                return;
            }
            let Some(job) = s.jobs.get_mut(&id) else {
                return;
            };
            if job.hosted.is_some() != hosted
                || job
                    .hosted
                    .as_ref()
                    .is_some_and(|s| s.terminal.is_some() || s.finish_done)
                || job.local_terminal.is_some()
                || job.remote_terminal.is_some()
            {
                return;
            }
            let job = Arc::make_mut(job);
            let mut terminal = TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0)
                .with_ran(Ran::Unknown("maybe".into()))
                .with_refusal_detail(format!("health_retired: {cause}"));
            if let Some(hosted) = job.hosted.as_mut() {
                terminal.wall_ms = hosted.elapsed_ms();
                // No execution result remains available. A finished or forgotten
                // broker record cannot accept a finish request; an expired Boat job
                // still needs its normal finish, but never another attach or cancel.
                hosted.terminal = Some(terminal.clone());
                if broker_done
                    || hosted
                        .placement
                        .as_ref()
                        .is_none_or(|p| !p.host.starts_with("boat:"))
                {
                    hosted.finish_done = true;
                    hosted.pending_finish = None;
                    if hosted.billing == crate::BillingStatus::Pending {
                        hosted.billing = crate::BillingStatus::Unavailable;
                    }
                }
                hosted.hosted_no_fallback = true;
            }
            // Callers retire only past the job's deadline, when the runner has
            // already ended it, so an undelivered cancel is moot.
            job.pending_cancel = false;
            job.local_terminal = Some(terminal);
            job.resume = None;
            job.terminal_observed_at_ms = Some(now);
            job.retain_until_ms = Some(now.saturating_add(RETENTION_MS));
            retired = true;
        })?;
        Ok(retired)
    }
    pub fn previous(&self, key: &str) -> BTreeMap<String, String> {
        self.state
            .lock()
            .unwrap()
            .snapshots
            .get(key)
            .cloned()
            .unwrap_or_default()
    }
    pub fn accepted(&self, key: String, commits: BTreeMap<String, String>) -> io::Result<()> {
        self.update(|s| {
            s.snapshot_used_at_ms.insert(key.clone(), now_ms());
            s.snapshots.insert(key, commits);
        })
    }
}

#[cfg(test)]
mod retention_tests {
    #[test]
    fn health_retirement_is_bounded_without_claiming_delivery_and_protects_live_jobs() {
        use super::*;
        let scratch = cortexkit_test_support::ScratchDir::new("health-summary-retention");
        let storage = Arc::new(Storage::open(&scratch).unwrap());
        let now = now_ms();
        let id = Uuid::now_v7();
        storage.create(id, 60, None, None, false).unwrap();
        assert!(storage
            .retire_health_job(id, "runner no longer knows this job", now)
            .unwrap());
        let job = storage.job(id).unwrap();
        assert!(job.terminal_delivered_at_ms.is_none());
        let mut state = storage.state.lock().unwrap();
        state.prune(now + RETENTION_MS - 1);
        assert!(state.jobs.contains_key(&id));
        state.prune(now + RETENTION_MS);
        assert!(!state.jobs.contains_key(&id));
        drop(state);
        // Health retires only past the job's deadline, when the runner has
        // already ended it, so an undelivered cancel no longer protects it.
        let cancelled = Uuid::now_v7();
        storage.create(cancelled, 60, None, None, false).unwrap();
        storage.cancel(cancelled, true).unwrap();
        assert!(storage
            .retire_health_job(cancelled, "runner no longer knows this job", now)
            .unwrap());
        assert!(!storage.job(cancelled).unwrap().pending_cancel);
        for protection in ["active", "hosted"] {
            let id = Uuid::now_v7();
            storage.create(id, 60, None, None, false).unwrap();
            let lease = (protection == "active").then(|| storage.lease_job(id));
            if protection == "hosted" {
                storage.hosted_route(id, Default::default()).unwrap();
            }
            assert!(!storage
                .retire_health_job(id, "runner no longer knows this job", now)
                .unwrap());
            drop(lease);
        }
    }

    #[test]
    fn direct_secret_hash_survives_reopen_and_expires_with_its_job() {
        use super::*;
        let scratch = cortexkit_test_support::ScratchDir::new("motor-direct-retention");
        let storage = Storage::open(&scratch).unwrap();
        let id = Uuid::now_v7();
        let secret = crate::direct_secret::DirectSecret::mint().unwrap();
        storage.create(id, 60, None, None, true).unwrap();
        storage.set_direct_secret_hash(id, secret.hash()).unwrap();
        assert!(storage.direct_authorized(id, Some(secret.expose())));
        assert!(!storage.direct_authorized(id, None));
        assert!(!storage.direct_authorized(Uuid::now_v7(), Some(secret.expose())));
        drop(storage);
        let storage = Storage::open(&scratch).unwrap();
        assert!(storage.direct_authorized(id, Some(secret.expose())));
        storage.terminal_observed(id).unwrap();
        storage.terminal_delivered(id).unwrap();
        Arc::make_mut(storage.state.lock().unwrap().jobs.get_mut(&id).unwrap()).retain_until_ms =
            Some(1);
        storage.update(|_| {}).unwrap();
        assert!(storage.job(id).is_none());
        assert!(!storage.direct_authorized(id, Some(secret.expose())));
        let state = durable_value(&scratch).unwrap().to_string();
        assert!(!state.contains("direct_secret_hash"));
        assert!(!state.contains(secret.expose()));
        let legacy: Job = serde_json::from_str(
            r#"{"queue_wait_limit_s":60,"pending_cancel":false,"local_terminal":null}"#,
        )
        .unwrap();
        assert!(legacy.direct_secret_hash.is_none());
        assert!(!serde_json::to_string(&legacy)
            .unwrap()
            .contains("direct_secret_hash"));
    }
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_jobs_expire_by_mint_time_without_terminal_timestamps() {
        let old = Uuid::now_v7();
        let (seconds, nanos) = old.get_timestamp().unwrap().to_unix();
        let minted = seconds * 1000 + u64::from(nanos) / 1_000_000;
        let now = minted + 49 * 60 * 60 * 1000;
        let fresh = Uuid::new_v7(uuid::Timestamp::from_unix(
            uuid::NoContext,
            now / 1000,
            ((now % 1000) * 1_000_000) as u32,
        ));
        let legacy = json!({
            "queue_wait_limit_s": 60, "pending_cancel": false, "local_terminal": null,
        });
        // The later legacy shape: the same three keys plus runner_instance.
        let routed = json!({
            "runner_instance": "main", "queue_wait_limit_s": 300,
            "pending_cancel": false, "local_terminal": null,
        });
        for record in [legacy, routed] {
            let mut state: State = serde_json::from_value(json!({
                "jobs": {old.to_string(): record, fresh.to_string(): record},
                "snapshots": {},
            }))
            .unwrap();

            state.prune(now);
            assert!(
                !state.jobs.contains_key(&old),
                "old legacy history must expire: {record}"
            );
            assert!(
                state.jobs.contains_key(&fresh),
                "fresh history must survive: {record}"
            );
        }
    }

    #[test]
    fn legacy_migration_preserves_richer_records_and_live_jobs() {
        let id = Uuid::now_v7();
        let (seconds, nanos) = id.get_timestamp().unwrap().to_unix();
        let minted = seconds * 1000 + u64::from(nanos) / 1_000_000;
        let now = minted + LEGACY_RETENTION_MS;
        let legacy = json!({
            "queue_wait_limit_s": 60, "pending_cancel": false, "local_terminal": null,
        });
        let load = |record| {
            serde_json::from_value::<State>(json!({
                "jobs": {id.to_string(): record}, "snapshots": {},
            }))
            .unwrap()
        };

        let mut state = load(legacy.clone());
        state.prune(now - 1);
        assert!(state.jobs.contains_key(&id), "the full horizon is retained");
        state.active_jobs.insert(id, 1);
        state.prune(now);
        assert!(state.jobs.contains_key(&id), "live streams fence migration");
        state.active_jobs.clear();
        Arc::make_mut(state.jobs.get_mut(&id).unwrap()).pending_cancel = true;
        state.prune(now);
        assert!(state.jobs.contains_key(&id), "cancel intent must survive");
        Arc::make_mut(state.jobs.get_mut(&id).unwrap()).pending_cancel = false;
        Arc::make_mut(state.jobs.get_mut(&id).unwrap()).retain_until_ms = Some(now + RETENTION_MS);
        state.prune(now);
        assert!(
            state.jobs.contains_key(&id),
            "caller access extends retention"
        );

        for (field, value) in [
            ("hosted", json!(null)),
            ("return_result", json!(null)),
            ("direct_secret_hash", json!(null)),
            ("gate_job", json!(false)),
            ("runner_instance", json!(null)),
            ("attribution", json!(null)),
            ("terminal_observed_at_ms", json!(null)),
            ("terminal_delivered_at_ms", json!(null)),
            ("retain_until_ms", json!(null)),
            ("workspace_key", json!(null)),
            ("build_server_job_id", json!(null)),
            ("unknown_future_field", json!(null)),
        ] {
            let mut record = legacy.clone();
            record[field] = value;
            let mut state = load(record);
            state.prune(now);
            assert!(
                state.jobs.contains_key(&id),
                "newer field {field} fences migration"
            );
            let mut rewritten: State =
                serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
            rewritten.prune(now);
            assert!(
                rewritten.jobs.contains_key(&id),
                "newer field {field} survives rewrite"
            );
        }

        let mut state = load(legacy);
        state.prune(minted - 1);
        assert!(state.jobs.contains_key(&id), "future IDs must survive");
        let job = state.jobs.remove(&id).unwrap();
        state.jobs.insert(Uuid::nil(), job);
        state.prune(now);
        assert!(
            state.jobs.contains_key(&Uuid::nil()),
            "non-v7 IDs must survive"
        );
    }

    #[test]
    fn pruning_removes_expired_terminals_and_inactive_snapshots() {
        let temp = cortexkit_test_support::ScratchDir::new("motor-storage-retention");
        let now = now_ms();
        let expired = Uuid::now_v7();
        let undelivered = Uuid::now_v7();
        let attachable = Uuid::now_v7();
        let cancelling = Uuid::now_v7();
        let legacy = Uuid::now_v7();
        let job = |delivered, until, pending| {
            json!({
                "queue_wait_limit_s": 60, "pending_cancel": pending, "local_terminal": null,
                "terminal_observed_at_ms": 1, "terminal_delivered_at_ms": delivered,
                "retain_until_ms": until, "workspace_key": "active",
            })
        };
        fs::write(temp.join("state.json"), serde_json::to_vec(&json!({
            "jobs": {
                expired.to_string(): job(json!(1), 1, false),
                undelivered.to_string(): job(serde_json::Value::Null, now.saturating_sub(60_000), false),
                attachable.to_string(): job(json!(1), now + 60_000, false),
                cancelling.to_string(): job(json!(1), 1, true),
                legacy.to_string(): {"queue_wait_limit_s": 60, "pending_cancel": false, "local_terminal": null},
            },
            "snapshots": {"active": {"repo":"commit"}, "inactive": {"repo":"old"}},
            "snapshot_used_at_ms": {"active": 1, "inactive": 1},
        })).unwrap()).unwrap();
        let storage = Storage::open(&temp).unwrap();
        assert!(
            storage.job(expired).is_none(),
            "delivered, expired history must be pruned"
        );
        assert!(
            storage.job(undelivered).is_none(),
            "an undelivered terminal expires at the same deadline as a delivered one"
        );
        for id in [attachable, cancelling, legacy] {
            assert!(
                storage.job(id).is_some(),
                "unsettled or attachable history must survive"
            );
        }
        assert!(!storage.previous("active").is_empty());
        assert!(storage.previous("inactive").is_empty());
        drop(storage);
        let reopened = Storage::open(&temp).unwrap();
        assert!(reopened.job(expired).is_none());
        assert!(reopened.job(undelivered).is_none());
    }

    #[test]
    fn stale_grace_prunes_unresolved_jobs_but_not_cleanup_holds() {
        let until = 1_000_000;
        let boundary = until + STALE_GRACE_MS;
        let observed_undelivered = Uuid::now_v7();
        let never_observed = Uuid::now_v7();
        let no_deadline_undelivered = Uuid::now_v7();
        let no_deadline_unobserved = Uuid::now_v7();
        let active = Uuid::now_v7();
        let cancelling = Uuid::now_v7();
        let cleanup = Uuid::now_v7();
        let finishing = Uuid::now_v7();
        let record = |observed: bool, delivered: bool| Job {
            queue_wait_limit_s: 60,
            terminal_observed_at_ms: observed.then_some(1),
            terminal_delivered_at_ms: delivered.then_some(1),
            retain_until_ms: Some(until),
            ..Job::default()
        };
        let mut state = State::default();
        state
            .jobs
            .insert(observed_undelivered, Arc::new(record(true, false)));
        state
            .jobs
            .insert(never_observed, Arc::new(record(false, false)));
        for (id, observed) in [
            (no_deadline_undelivered, true),
            (no_deadline_unobserved, false),
        ] {
            let mut job = record(observed, false);
            job.retain_until_ms = None;
            state.jobs.insert(id, Arc::new(job));
        }
        state.jobs.insert(active, Arc::new(record(true, true)));
        state.active_jobs.insert(active, 1);
        state.jobs.insert(
            cancelling,
            Arc::new(Job {
                pending_cancel: true,
                ..record(true, true)
            }),
        );
        state.jobs.insert(
            cleanup,
            Arc::new(Job {
                hosted: Some(crate::HostedJobState {
                    lease_attempted: true,
                    ..crate::HostedJobState::default()
                }),
                ..record(true, true)
            }),
        );
        state.jobs.insert(
            finishing,
            Arc::new(Job {
                hosted: Some(crate::HostedJobState {
                    finish_done: true,
                    pending_finish: Some(crate::hosted::placement::Finish {
                        outcome: "exit".into(),
                        run_ms: 1,
                        cpu_probe: None,
                    }),
                    ..crate::HostedJobState::default()
                }),
                ..record(true, true)
            }),
        );

        state.prune(until - 1);
        assert!(state.jobs.contains_key(&observed_undelivered));
        state.prune(until);
        assert!(!state.jobs.contains_key(&observed_undelivered));
        state.prune(boundary);
        assert!(state.jobs.contains_key(&never_observed));

        state.prune(boundary + 1);
        assert!(!state.jobs.contains_key(&never_observed));
        for id in [active, cancelling, cleanup, finishing] {
            assert!(state.jobs.contains_key(&id), "cleanup hold lost: {id}");
        }
        for id in [no_deadline_undelivered, no_deadline_unobserved] {
            assert!(
                state.jobs.contains_key(&id),
                "a record without a retention deadline changed rules: {id}"
            );
        }
    }

    #[test]
    fn unresolved_jobs_use_saved_finite_deadlines_but_keep_unbounded_jobs() {
        let submitted = 10_000;
        let queue_wait = 30;
        let time_limit = 120;
        let queued = Uuid::now_v7();
        let running = Uuid::now_v7();
        let unbounded = Uuid::now_v7();
        let mut state = State::default();
        state.jobs.insert(
            queued,
            Arc::new(Job {
                queue_wait_limit_s: queue_wait,
                resume: Some(json!({
                    "submitted_at_ms": submitted,
                    "request": {"timeout": time_limit},
                })),
                ..Job::default()
            }),
        );
        let execution_deadline = submitted + (time_limit + queue_wait) * 1000;
        let health_deadline = execution_deadline + 600_000;
        for (id, deadline, retention) in [
            (running, health_deadline, None),
            (unbounded, u64::MAX, Some(submitted)),
        ] {
            state.jobs.insert(
                id,
                Arc::new(Job {
                    health_deadline_ms: Some(deadline),
                    retain_until_ms: retention,
                    ..Job::default()
                }),
            );
        }

        let grace = RETENTION_MS + STALE_GRACE_MS;
        state.prune(execution_deadline + grace);
        assert!(state.jobs.contains_key(&queued));
        state.prune(execution_deadline + grace + 1);
        assert!(!state.jobs.contains_key(&queued));
        state.prune(health_deadline + grace);
        assert!(state.jobs.contains_key(&running));
        state.prune(health_deadline + grace + 1);
        assert!(!state.jobs.contains_key(&running));
        assert!(state.jobs.contains_key(&unbounded));
    }

    #[test]
    fn stale_job_pruning_survives_journal_and_checkpoint_reopen() {
        let temp = cortexkit_test_support::ScratchDir::new("motor-storage-stale-reopen");
        let storage = Storage::open(&temp).unwrap();
        let observed_undelivered = Uuid::now_v7();
        let never_observed = Uuid::now_v7();
        for id in [observed_undelivered, never_observed] {
            storage.create(id, 60, None, None, false).unwrap();
        }
        storage.terminal_observed(observed_undelivered).unwrap();
        let stale_until = now_ms().saturating_sub(STALE_GRACE_MS + 1);
        {
            let mut state = storage.state.lock().unwrap();
            for id in [observed_undelivered, never_observed] {
                Arc::make_mut(state.jobs.get_mut(&id).unwrap()).retain_until_ms = Some(stale_until);
            }
        }
        storage.update(|_| {}).unwrap();
        for id in [observed_undelivered, never_observed] {
            assert!(storage.job(id).is_none(), "stale job survived: {id}");
        }

        let durable = durable_value(&temp).unwrap();
        let checkpoint_jobs = durable["jobs"].as_object().unwrap();
        for id in [observed_undelivered, never_observed] {
            assert!(
                !checkpoint_jobs.contains_key(&id.to_string()),
                "journal replay resurrected {id}"
            );
        }
        storage.shutdown().unwrap();
        let checkpoint: serde_json::Value =
            serde_json::from_slice(&fs::read(temp.join("state.json")).unwrap()).unwrap();
        let checkpoint_jobs = checkpoint["jobs"].as_object().unwrap();
        for id in [observed_undelivered, never_observed] {
            assert!(
                !checkpoint_jobs.contains_key(&id.to_string()),
                "checkpoint retained {id}"
            );
        }
        drop(storage);

        let reopened = Storage::open(&temp).unwrap();
        for id in [observed_undelivered, never_observed] {
            assert!(reopened.job(id).is_none(), "reopen resurrected {id}");
        }
    }

    #[test]
    fn caller_access_and_live_streams_fence_pruning() {
        let temp = cortexkit_test_support::ScratchDir::new("motor-storage-active");
        let storage = Arc::new(Storage::open(&temp).unwrap());
        let id = Uuid::now_v7();
        storage
            .create(id, 60, None, Some("windows".into()), false)
            .unwrap();
        storage.terminal_observed(id).unwrap();
        storage.terminal_delivered(id).unwrap();
        Arc::make_mut(storage.state.lock().unwrap().jobs.get_mut(&id).unwrap()).retain_until_ms =
            Some(1);
        storage.retain_job(id, None).unwrap();
        assert!(storage.job(id).unwrap().retain_until_ms.unwrap() > now_ms());
        assert_eq!(
            storage.job(id).unwrap().runner_instance.as_deref(),
            Some("windows")
        );

        let lease = storage.lease_job(id);
        Arc::make_mut(storage.state.lock().unwrap().jobs.get_mut(&id).unwrap()).retain_until_ms =
            Some(1);
        storage.update(|_| {}).unwrap();
        assert!(
            storage.job(id).is_some(),
            "an attached stream keeps its routing record"
        );
        drop(lease);
        storage.update(|_| {}).unwrap();
        assert!(storage.job(id).is_none());
    }

    #[test]
    fn legacy_local_terminal_can_be_acknowledged_without_shortening_retention() {
        let temp = cortexkit_test_support::ScratchDir::new("motor-storage-legacy-delivery");
        let id = Uuid::now_v7();
        let terminal = TerminalRecord::new(
            id,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerFull,
            },
            0,
            0,
            0,
        )
        .with_ran(Ran::None);
        fs::write(
            temp.join("state.json"),
            serde_json::to_vec(&json!({
                "jobs": {id.to_string(): {
                    "queue_wait_limit_s": 60, "pending_cancel": false, "local_terminal": terminal,
                }}, "snapshots": {},
            }))
            .unwrap(),
        )
        .unwrap();
        let storage = Storage::open(&temp).unwrap();
        assert!(storage.job(id).unwrap().terminal_delivered_at_ms.is_none());
        storage.terminal_delivered(id).unwrap();
        let job = storage.job(id).unwrap();
        assert!(job.terminal_observed_at_ms.is_some());
        assert!(job.terminal_delivered_at_ms.is_some());
        Arc::make_mut(storage.state.lock().unwrap().jobs.get_mut(&id).unwrap()).retain_until_ms =
            Some(u64::MAX);
        storage.retain_job(id, None).unwrap();
        storage.cancel(id, true).unwrap();
        storage.terminal_delivered(id).unwrap();
        assert_eq!(storage.job(id).unwrap().retain_until_ms, Some(u64::MAX));
    }
}

#[cfg(test)]
mod retention_renewal_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn status_poll_retention_writes_once_per_job_per_minute() {
        const JOBS: usize = 8;
        let scratch = cortexkit_test_support::ScratchDir::new("motor-retention-polls");
        let storage = Storage::open(&scratch).unwrap();
        let ids: Vec<_> = (0..JOBS).map(|_| Uuid::now_v7()).collect();
        for id in &ids {
            storage.create(*id, 60, None, None, false).unwrap();
        }
        let start = now_ms().div_ceil(RETENTION_RENEWAL_MS) * RETENTION_RENEWAL_MS;
        let before = storage.write_count.load(Ordering::SeqCst);
        for second in 1..=120 {
            for id in &ids {
                storage
                    .retain_job_at(*id, None, start + second * 1000)
                    .unwrap();
            }
        }
        let writes = storage.write_count.load(Ordering::SeqCst) - before;
        eprintln!(
            "{JOBS} jobs x 120 status polls: {writes} durable state writes (expected {})",
            JOBS * 2
        );
        assert_eq!(writes, JOBS * 2);

        drop(storage);
        let reopened = Storage::open(&scratch).unwrap();
        for id in ids {
            assert_eq!(
                reopened.job(id).unwrap().retain_until_ms,
                Some(start + 120_000 + RETENTION_MS),
                "the last poll's full horizon must survive a restart"
            );
        }
    }

    #[test]
    fn covered_retention_skips_io_but_new_deadlines_and_cancellation_are_synchronous() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-retention-io");
        let storage = Storage::open(&scratch).unwrap();
        let id = Uuid::now_v7();
        storage.create(id, 60, None, None, false).unwrap();
        let start = now_ms().div_ceil(RETENTION_RENEWAL_MS) * RETENTION_RENEWAL_MS;
        storage
            .retain_job_at(id, Some("original".into()), start + 1)
            .unwrap();
        let until = start + RETENTION_RENEWAL_MS + RETENTION_MS;
        assert_eq!(storage.job(id).unwrap().retain_until_ms, Some(until));
        let before = storage.write_count.load(Ordering::SeqCst);

        // A read-only journal descriptor makes any actual append fail. Covered
        // deadlines must still succeed without reaching the persistence backend.
        if let journal::Backend::Journal(j) = &mut *storage.persistence.backend.lock().unwrap() {
            j.set_append_readonly(true);
        } else {
            panic!("test requires the journal backend");
        }
        storage
            .retain_job_at(id, None, start + RETENTION_RENEWAL_MS - 1)
            .unwrap();
        storage
            .retain_job_at(id, Some("original".into()), start + RETENTION_RENEWAL_MS)
            .unwrap();
        storage
            .retain_job_at(Uuid::now_v7(), None, start + RETENTION_RENEWAL_MS)
            .unwrap();
        assert!(storage
            .retain_job_at(id, None, start + RETENTION_RENEWAL_MS + 1)
            .is_err());
        assert!(storage
            .retain_job_at(id, Some("changed".into()), start + 2)
            .is_err());
        assert!(storage.cancel(id, true).is_err());
        assert_eq!(storage.write_count.load(Ordering::SeqCst), before);
        let job = storage.job(id).unwrap();
        assert_eq!(job.retain_until_ms, Some(until));
        assert_eq!(job.workspace_key.as_deref(), Some("original"));
        assert!(!job.pending_cancel);

        if let journal::Backend::Journal(j) = &mut *storage.persistence.backend.lock().unwrap() {
            j.set_append_readonly(false);
        }
        storage
            .retain_job_at(id, Some("changed".into()), start + 2)
            .unwrap();
        assert_eq!(storage.write_count.load(Ordering::SeqCst), before + 1);
        drop(storage);
        let reopened = Storage::open(&scratch).unwrap();
        let job = reopened.job(id).unwrap();
        assert_eq!(job.workspace_key.as_deref(), Some("changed"));
        assert_eq!(job.retain_until_ms, Some(until));
    }

    #[test]
    fn the_cancel_flag_is_read_without_copying_the_job() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-pending-cancel");
        let storage = Storage::open(&scratch).unwrap();
        let id = Uuid::now_v7();
        storage.create(id, 30, None, None, false).unwrap();
        let change = |change: &dyn Fn(&mut Job)| {
            storage
                .update(|state| change(Arc::make_mut(state.jobs.get_mut(&id).unwrap())))
                .unwrap();
        };
        change(&|job| job.return_requested = Some(vec!["path".repeat(1000); 64]));
        for pending in [false, true, false] {
            change(&|job| job.pending_cancel = pending);
            assert_eq!(
                crate::allocation_tests::peak(|| storage.pending_cancel(id)),
                (pending, 0)
            );
        }
        assert!(!storage.pending_cancel(Uuid::now_v7()));
    }

    #[test]
    fn retention_rounding_saturates_and_never_shortens_a_longer_deadline() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-retention-overflow");
        let storage = Storage::open(&scratch).unwrap();
        let id = Uuid::now_v7();
        storage.create(id, 60, None, None, false).unwrap();
        storage.retain_job_at(id, None, u64::MAX).unwrap();
        assert_eq!(storage.job(id).unwrap().retain_until_ms, Some(u64::MAX));
        let before = storage.write_count.load(Ordering::SeqCst);
        storage.retain_job_at(id, None, now_ms()).unwrap();
        assert_eq!(storage.write_count.load(Ordering::SeqCst), before);
        drop(storage);
        let reopened = Storage::open(&scratch).unwrap();
        assert_eq!(reopened.job(id).unwrap().retain_until_ms, Some(u64::MAX));
    }
}

#[cfg(test)]
mod verified_tip_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    fn record(at: u64) -> VerifiedTip {
        VerifiedTip {
            remote_url: "https://example.invalid/repo.git".into(),
            branch: "refs/heads/main".into(),
            commit: "a".repeat(40),
            verified_at_ms: at,
        }
    }

    #[test]
    fn verified_tip_age_is_bounded_and_future_timestamps_are_refused() {
        let tip = record(100);
        assert!(!tip.fresh(99));
        assert!(tip.fresh(100));
        assert!(tip.fresh(100 + RETENTION_MS - 1));
        assert!(!tip.fresh(100 + RETENTION_MS));
        let mut state = State::default();
        state.verified_tips.insert("expired".into(), record(100));
        assert!(state.prune(100 + RETENTION_MS));
        assert!(state.verified_tips.is_empty());
    }

    #[test]
    fn verified_tips_keep_only_256_repositories_and_one_tip_each() {
        let mut state = State::default();
        for n in 0..258 {
            state.verified_tips.insert(n.to_string(), record(n + 1));
        }
        assert!(state.prune(300));
        assert_eq!(state.verified_tips.len(), MAX_VERIFIED_TIPS);
        assert!(!state.verified_tips.contains_key("0"));
        assert!(!state.verified_tips.contains_key("1"));
        assert!(state.verified_tips.contains_key("257"));

        let scratch = ScratchDir::new("motor-verified-tip-state");
        let storage = Storage::open(&scratch).unwrap();
        storage.verify_tip("repo".into(), record(0)).unwrap();
        let mut next = record(0);
        next.commit = "b".repeat(40);
        storage.verify_tip("repo".into(), next).unwrap();
        assert_eq!(storage.state.lock().unwrap().verified_tips.len(), 1);
        let verified = storage.verified_tip("repo").unwrap();
        assert_eq!(verified.commit, "b".repeat(40));
        assert_eq!(
            storage.verified_tip("repo").unwrap().verified_at_ms,
            verified.verified_at_ms
        );
    }

    #[test]
    fn negative_cache_keys_all_verification_inputs_and_is_bounded() {
        let scratch = ScratchDir::new("motor-failed-tip-state");
        let storage = Storage::open(&scratch).unwrap();
        let now = Instant::now();
        let key = VerificationKey {
            repository: "repo".into(),
            remote_url: "origin".into(),
            branch: "refs/heads/main".into(),
            commit: "a".repeat(40),
        };
        storage.tip_failed(key.clone(), now);
        assert!(storage.tip_failed_recently(&key, now));
        for field in 0..4 {
            let mut changed = key.clone();
            match field {
                0 => changed.repository.push_str("-other"),
                1 => changed.remote_url.push_str("-other"),
                2 => changed.branch.push_str("-other"),
                _ => changed.commit = "b".repeat(40),
            }
            assert!(!storage.tip_failed_recently(&changed, now));
        }
        for n in 0..MAX_FAILED_TIPS {
            let mut next = key.clone();
            next.repository = n.to_string();
            storage.tip_failed(next, now + Duration::from_millis(n as u64 + 1));
        }
        assert_eq!(storage.failed_tips.lock().unwrap().len(), MAX_FAILED_TIPS);
        assert!(!storage.tip_failed_recently(&key, now + Duration::from_secs(1)));
    }
}

// Only Unix copies open files into a child before it starts another program.
#[cfg(all(test, unix))]
mod lease_release_tests {
    use super::*;
    use std::os::fd::FromRawFd;

    /// A child forked from this process that parks before exec, holding a
    /// copy of every descriptor the process had open at fork time.
    ///
    /// This is what motor-runner's Linux launch backend does when the tests
    /// run it in-process: its child waits on a gate pipe until the job's start
    /// record is durably saved, which on a loaded machine takes many
    /// milliseconds. Close-on-exec does not help until the child execs.
    struct ParkedChild {
        pid: libc::pid_t,
        gate: Option<File>,
    }
    impl ParkedChild {
        fn fork() -> Self {
            let mut fds = [0; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            // Keep the pipe out of processes other tests exec meanwhile, so
            // only this child can hold its read end open.
            for fd in fds {
                assert_eq!(
                    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                    0
                );
            }
            let [read, write] = fds;
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork: {}", io::Error::last_os_error());
            if pid == 0 {
                // Only async-signal-safe calls between fork and exit: another
                // thread may hold the allocator's lock.
                unsafe {
                    libc::close(write);
                    let mut byte = 0u8;
                    while libc::read(read, (&mut byte as *mut u8).cast(), 1) < 0 {}
                    libc::_exit(0);
                }
            }
            unsafe { libc::close(read) };
            Self {
                pid,
                gate: Some(unsafe { File::from_raw_fd(write) }),
            }
        }
    }
    impl Drop for ParkedChild {
        fn drop(&mut self) {
            // Closing the gate lets the child read end-of-file and exit.
            drop(self.gate.take());
            let mut status = 0;
            unsafe { libc::waitpid(self.pid, &mut status, 0) };
        }
    }

    /// Dropping a store must release its lease at once, even when a forked
    /// child still shares the lease file's open file description; otherwise
    /// an immediate reopen in the same process (or by a restarted daemon)
    /// sees the lease as held by another process.
    #[test]
    fn dropped_store_releases_its_lease_while_a_forked_child_shares_the_descriptor() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-storage-lease-release");
        for round in 0..20 {
            let storage = Storage::open(&scratch).unwrap();
            let child = ParkedChild::fork();
            drop(storage);
            let reopened = Storage::open(&scratch)
                .unwrap_or_else(|error| panic!("round {round}: reopen after drop: {error}"));
            assert_eq!(
                Storage::open(&scratch).err().map(|error| error.kind()),
                Some(io::ErrorKind::WouldBlock),
                "round {round}: the reopened store must still own the lease exclusively"
            );
            drop(reopened);
            drop(child);
        }
    }
}
