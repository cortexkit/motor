//! Host observations, durable settlement records and the serialized broker outbox.
use crate::state::{Error, Host, LeaseState, Refusal, Snapshot};
use motor_lease::{Heartbeat, HostHeaders, JobState, OomKill, RunningJob, Usage, UsageOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const DELIVERY_GRACE_MS: u64 = 60_000;
pub const OUTBOX_MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// How many rejected requests the journal keeps for diagnosis; older ones are dropped.
pub const REJECTED_OUTBOX_LIMIT: usize = 32;
/// How long a finished job's records stay on the host once nothing else holds
/// them: one hour. The broker keeps the billing record of every settled job
/// (its size, placement, run interval and usage) for 13 months, so the host
/// is not a second store of billing history; a server can disappear at any
/// time. The host keeps a job only while it still needs it: its lease is open,
/// its usage report is not yet acknowledged, or its token can still be
/// replayed. The hour after that covers late reattaches and lets an operator
/// look at a job that just ended.
pub const RECORD_RETENTION_MS: u64 = 60 * 60 * 1000;
pub const REPLAY_RETENTION_MS: u64 = (24 * 60 * 60 + 300) * 1000;

/// Whether a job's returned-file chunks are past their retention period of
/// `RECORD_RETENTION_MS` after the job ended; never while the job has no
/// recorded end.
///
/// The lease end alone is not the period's start. A lifecycle terminal that
/// reaches the host as replayed backlog sets it to a lower bound: the last
/// moment the previous host process was alive, which can be hours before the
/// job really ended, and even before it started. The host's own observation
/// times of that terminal bound it from above, so the period runs from the
/// latest of them, as the record pruning in `prune_retention` does, and never
/// from before the job's start (a provider-managed host keeps no observation
/// times).
#[cfg(unix)]
pub(crate) fn chunk_retention_over(snapshot: &Snapshot, job: &str, now_ms: u64) -> bool {
    let Some(lease) = snapshot.leases.get(job) else {
        return false;
    };
    let Some(ended) = lease.ended_at_ms else {
        return false;
    };
    let billing = snapshot.billing.get(job);
    let end = [
        lease.started_at_ms,
        billing.and_then(|b| b.ended_observed_ms),
        billing.and_then(|b| b.terminal_received_ms),
    ]
    .into_iter()
    .flatten()
    .fold(ended, u64::max);
    now_ms.saturating_sub(end) >= RECORD_RETENTION_MS
}
/// At most this many jobs are deleted per retention pass, so one pass after a
/// long outage never holds the host-state mutex (and with it admission) for a
/// large rewrite. Later passes delete the rest.
pub const RETENTION_BATCH: usize = 256;
/// How often the host tick runs a retention pass while nothing is left over.
pub const RETENTION_INTERVAL_MS: u64 = 10 * 60 * 1000;
/// Bound storage without ever evicting an unexpired, acknowledged fence.
pub const REVOCATION_CAP: usize = 4096;

// Let the runner report its own deadline terminal before the host backstop cancels.
pub(crate) const BACKSTOP_CANCEL_GRACE_MS: u64 = 30_000;
const LOST_SETTLEMENT_GRACE_MS: u64 = 300_000;
pub(crate) const LOST_GUEST_CHECK_MS: u64 = 30_000;
pub(crate) const LOST_GUEST_POLL_MS: u64 = 2_000;

pub(crate) struct LostCheck {
    // Use the host observation clock for the deadline, polling and reply acceptance.
    deadline_ms: u64,
    next_poll_ms: u64,
    in_flight: bool,
    report: Option<LostReport>,
}

#[derive(Debug)]
enum LostReport {
    Ended(&'static str),
    Running,
    Unknown,
}

fn lost_report(job: &str, reply: Value) -> LostReport {
    if reply["ok"] != true {
        return LostReport::Unknown;
    }
    let Ok(status) = serde_json::from_value::<motor_protocol::JobStatusReply>(reply) else {
        return LostReport::Unknown;
    };
    if status.job_id.to_string() != job {
        return LostReport::Unknown;
    }
    if status
        .terminal
        .is_some_and(|terminal| terminal.job_id.to_string() == job && terminal.execution_ended())
    {
        LostReport::Ended("terminal_record")
    } else if status.unit.as_ref().is_some_and(|unit| !unit.is_empty())
        && status.unit_alive == Some(false)
    {
        LostReport::Ended("unit_confirmed_gone")
    } else if status.unit_alive == Some(true) || status.state == "running" {
        LostReport::Running
    } else {
        LostReport::Unknown
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct JobBilling {
    pub started_live: bool,
    pub terminal_live: bool,
    pub ended_observed_ms: Option<u64>,
    pub terminal_received_ms: Option<u64>,
    pub terminal: Option<Value>,
    pub cancelled_at_cap: bool,
    pub host_settled: bool,
    pub synthesized_output: Option<Value>,
    pub hosted_terminal: Option<Value>,
    pub usage: Option<Usage>,
    pub enqueued: bool,
    pub delivered: bool,
    pub mem_peak_mib: Option<u64>,
    /// Untrusted guest telemetry, reported for display only. Never used for
    /// billing, admission or placement calculations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_working_peak_mib: Option<u64>,
}
impl crate::state::Record for JobBilling {
    const TRACKS_OPEN: bool = true;
    /// Until its usage is computed and queued for the broker.
    fn is_open(&self) -> bool {
        self.usage.is_none() || !self.enqueued
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Request {
    pub path: String,
    pub body: Vec<u8>,
    pub created_ms: u64,
    pub job: Option<String>,
}

/// No live end and no live start means the guest ran wholly outside observation.
/// Guest-supplied clocks and durations are deliberately not inputs to settlement.
pub(crate) fn finalize_ready(next: &mut Snapshot, now_ms: u64) {
    // A billing record with usage is final. A lease can also end before it
    // has a billing record; this snapshot's lease changes show those, and the
    // next billing tick gives a record to any lease saved without one.
    let jobs: std::collections::BTreeSet<String> = next
        .billing
        .open()
        .filter(|(_, b)| b.usage.is_none())
        .map(|(job, _)| job)
        .chain(
            next.leases
                .changed_keys()
                .filter(|job| !next.billing.contains_key(job)),
        )
        .filter(|job| {
            next.leases
                .get(job)
                .is_some_and(|lease| lease.state == LeaseState::Ended)
        })
        .cloned()
        .collect();
    for job in &jobs {
        finalize_ready_job(next, job, now_ms);
    }
}

/// Computes usage for one ended lease from the observations still on record.
pub(crate) fn finalize_ready_job(next: &mut Snapshot, job: &str, now_ms: u64) {
    let lease = &next.leases[job];
    let b = next.billing.entry(job.to_owned()).or_default();
    if b.usage.is_some() {
        return;
    }
    if next
        .per_job
        .executions
        .get(job)
        .and_then(|e| e.evidence.as_ref())
        .is_some_and(|e| e.usage_inputs.is_some())
    {
        return;
    }
    let zero = next.zero_usage.get(job);
    if b.terminal.is_none() && zero.is_none() {
        return;
    }
    let observed_end = *b.ended_observed_ms.get_or_insert(now_ms);
    let start = lease.started_at_ms.unwrap_or(observed_end);
    let mut end = lease
        .ended_at_ms
        .unwrap_or(observed_end)
        .min(start.saturating_add(lease.claims.max_s.saturating_mul(1000)));
    if end < start || (!b.started_live && !b.terminal_live) {
        end = start;
    }
    let outcome = if b.host_settled {
        UsageOutcome::Lost
    } else if lease.started_at_ms.is_none() {
        UsageOutcome::Cancelled
    } else if b.cancelled_at_cap
        || b.terminal
            .as_ref()
            .is_some_and(|t| t["killed"] == "deadline")
    {
        UsageOutcome::Timeout
    } else if b.terminal.as_ref().is_some_and(|t| t["killed"] == "cancel") {
        UsageOutcome::Cancelled
    } else {
        match b
            .terminal
            .as_ref()
            .and_then(|t| t["outcome"]["type"].as_str())
        {
            // Windows preserves its unsigned exit status in a distinct wire variant.
            Some("exit" | "windows_exit") => UsageOutcome::Exit,
            Some("signal") => UsageOutcome::Signal,
            _ => UsageOutcome::Cancelled,
        }
    };
    let usage = Usage {
        job_id: job.to_owned(),
        vcpus: lease.claims.vcpus,
        started_at_ms: start,
        ended_at_ms: end,
        mem_peak_mib: lease.started_at_ms.and(b.mem_peak_mib),
        egress_bytes: None,
        outcome,
        mem_working_peak_mib: if next.per_job.executions.contains_key(job) {
            Some(b.mem_working_peak_mib)
        } else {
            lease.started_at_ms.and(b.mem_working_peak_mib).map(Some)
        },
        mem_over_mib_ms: if next.per_job.executions.contains_key(job)
            && lease.claims.mem_burst_mib.is_some()
        {
            Some(
                b.terminal
                    .as_ref()
                    .and_then(|t| t["mem_over_mib_ms"].as_u64()),
            )
        } else {
            None
        },
        oom_kill: b.terminal.as_ref().and_then(|terminal| {
            match terminal["oom_kill"]["cause"].as_str() {
                Some("job_limit") => Some(OomKill::JobLimit),
                Some("host_pressure") => Some(OomKill::HostPressure),
                Some("host_oom") => Some(OomKill::HostOom),
                _ => None,
            }
        }),
    };
    let billed = u64::from(usage.vcpus)
        .saturating_mul(end.saturating_sub(start))
        .min(
            u64::from(usage.vcpus)
                .saturating_mul(lease.claims.max_s.max(10))
                .saturating_mul(1000),
        );
    b.hosted_terminal = Some(json!({"type":"hosted_terminal", "job_id":job,
            "placement":format!("first_party/{}", lease.claims.placement.host),
            "billed_vcpu_ms":billed, "max_runtime_s":lease.claims.max_s}));
    b.usage = Some(usage);
}

impl Host {
    pub fn start_billing(&mut self, now_ms: u64) -> Result<(), Error> {
        self.restart_ms = now_ms;
        self.prior_alive_ms = self.snapshot.last_alive;
        if self.prior_alive_ms > 0 {
            tracing::warn!(
                last_alive = self.prior_alive_ms,
                restart = now_ms,
                "host_observation_outage"
            );
        }
        let mut next = self.snapshot.clone();
        next.counter = next
            .counter
            .saturating_add(1)
            .max(now_ms.saturating_mul(1000));
        crate::state::settlement::bound_unobserved_jobs(&mut next, self.prior_alive_ms, now_ms);
        let unrecorded = end_unrecorded_usage(&mut next, now_ms);
        #[cfg(target_os = "linux")]
        self.scrub_accounting_at_start(&mut next);
        self.save(next)?;
        if unrecorded > 0 {
            tracing::warn!(jobs = unrecorded, "usage_report_end_assumed_at_start");
        }
        Ok(())
    }
    pub fn reserve_counter(&mut self) -> Result<u64, Error> {
        let mut next = self.snapshot.clone();
        next.counter = next
            .counter
            .checked_add(1)
            .ok_or_else(|| std::io::Error::other("host counter exhausted"))?;
        let counter = next.counter;
        self.save(next)?;
        Ok(counter)
    }
    pub fn receive_terminal(&mut self, job: &str, frame: Value, now_ms: u64) -> Result<(), Error> {
        self.receive_terminal_observed(job, frame, now_ms, true)
    }
    pub fn receive_terminal_observed(
        &mut self,
        job: &str,
        frame: Value,
        now_ms: u64,
        live: bool,
    ) -> Result<(), Error> {
        if self.provider_managed {
            return Ok(());
        }
        if self.snapshot.per_job.executions.contains_key(job) {
            return self.receive_job_terminal(job, frame, now_ms, live);
        }
        let mut next = self.snapshot.clone();
        if next.billing.get(job).is_some_and(|b| b.host_settled) {
            log_settled_terminal(&next, job, now_ms);
            return Ok(());
        }
        let b = next.billing.entry(job.to_owned()).or_default();
        if b.terminal.is_some() {
            return Ok(());
        }
        b.terminal_received_ms = Some(now_ms);
        b.terminal_live |= live;
        b.terminal = Some(frame);
        finalize_ready(&mut next, now_ms);
        self.save(next)
    }
    pub fn billing_tick(&mut self, now_ms: u64) -> Result<(), Error> {
        if self.provider_managed {
            // Provider usage is measured outside this sandbox. Only cancellation
            // is local: a disconnected requester must not disable the run cap.
            let mut next = self.snapshot.clone();
            for (job, lease) in &next.leases {
                if lease.state == LeaseState::Started
                    && lease.started_at_ms.is_some_and(|started| {
                        now_ms
                            >= started
                                .saturating_add(lease.claims.max_s.saturating_mul(1000))
                                .saturating_add(BACKSTOP_CANCEL_GRACE_MS)
                    })
                {
                    next.pending_cancels
                        .insert(job.clone(), lease.tenant.clone());
                }
            }
            if next.pending_cancels != self.snapshot.pending_cancels {
                self.save(next)?;
            }
            return Ok(());
        }
        let mut next = self.snapshot.clone();
        let mut lost = Vec::new();
        let mut new_checks = Vec::new();
        // Only a started lease changes here. Any other lease at most gains
        // an empty billing record.
        let jobs: std::collections::BTreeSet<String> = next
            .leases
            .open()
            .filter(|(_, lease)| lease.state == LeaseState::Started)
            .map(|(job, _)| job)
            .chain(
                self.unbilled
                    .iter()
                    .chain(next.leases.changed_keys())
                    .filter(|job| next.leases.contains_key(job) && !next.billing.contains_key(job)),
            )
            .cloned()
            .collect();
        for job in &jobs {
            let lease = next.leases.get_mut(job).expect("listed lease");
            let b = next.billing.entry(job.clone()).or_default();
            if lease.state == LeaseState::Started {
                let cap = lease
                    .started_at_ms
                    .unwrap_or(now_ms)
                    .saturating_add(lease.claims.max_s.saturating_mul(1000));
                if let Some(receipt) = b.terminal_received_ms {
                    if now_ms >= receipt.saturating_add(30_000) {
                        lease.state = LeaseState::Ended;
                        lease.ended_at_ms = Some(receipt);
                        b.ended_observed_ms = Some(receipt);
                    }
                } else if now_ms >= cap {
                    if !b.cancelled_at_cap && now_ms >= cap.saturating_add(BACKSTOP_CANCEL_GRACE_MS)
                    {
                        b.cancelled_at_cap = true;
                        next.pending_cancels
                            .insert(job.clone(), lease.tenant.clone());
                    }
                    if now_ms >= cap.saturating_add(LOST_SETTLEMENT_GRACE_MS)
                        && !next.per_job.executions.contains_key(job)
                    {
                        let check = self.lost_checks.entry(job.clone()).or_insert_with(|| {
                            // Send a fresh hard cancel before inspecting this job, even
                            // if the earlier cap backstop was already acknowledged.
                            next.pending_cancels
                                .insert(job.clone(), lease.tenant.clone());
                            new_checks.push(job.clone());
                            LostCheck {
                                deadline_ms: cap
                                    .saturating_add(LOST_SETTLEMENT_GRACE_MS)
                                    .saturating_add(LOST_GUEST_CHECK_MS),
                                next_poll_ms: now_ms,
                                in_flight: false,
                                report: None,
                            }
                        });
                        let ended = match check.report {
                            Some(LostReport::Ended(proof)) => Some(proof),
                            _ => None,
                        };
                        // An accepted cancel starts TERM/KILL escalation; it does not
                        // prove the unit is already gone. Keep polling until the end
                        // of the shared window before acting on a running reply.
                        let reason = if ended.is_some() {
                            "guest_confirmed_ended"
                        } else if now_ms >= check.deadline_ms {
                            if matches!(check.report, Some(LostReport::Running)) {
                                "guest_still_running_after_cancel"
                            } else {
                                "guest_unknown_or_timeout"
                            }
                        } else {
                            continue;
                        };
                        lost.push((
                            job.clone(),
                            lease.tenant.clone(),
                            lease.started_at_ms,
                            lease.claims.max_s,
                            cap,
                            ended,
                            reason,
                        ));
                        settle_lost(lease, b, cap, now_ms);
                    }
                }
            }
        }
        finalize_ready(&mut next, now_ms);
        enqueue_usage(&mut next, now_ms);
        // Comparing a copy with its original reads only the changed records.
        if next != self.snapshot {
            if let Err(error) = self.save(next) {
                for job in new_checks {
                    self.lost_checks.remove(&job);
                }
                return Err(error);
            }
        }
        self.lost_checks.retain(|job, _| {
            self.snapshot
                .leases
                .get(job)
                .is_some_and(|lease| lease.state == LeaseState::Started)
        });
        for (job_id, tenant, started_at_ms, max_s, cap_ms, ended, reason) in lost {
            if let Some(guest_report) = ended {
                tracing::warn!(
                    job_id,
                    tenant,
                    guest_report,
                    "lease_settled_lost_guest_confirmed_ended"
                );
            } else {
                tracing::warn!(
                    job_id,
                    tenant,
                    started_at_ms,
                    max_s,
                    cap_ms,
                    reason,
                    "lease_settled_lost_guest_unconfirmed"
                );
            }
        }
        Ok(())
    }

    pub(crate) fn lost_checks_due(&mut self, now_ms: u64) -> Vec<(String, String)> {
        let mut due = Vec::new();
        for (job, check) in &mut self.lost_checks {
            if !check.in_flight
                && !matches!(check.report, Some(LostReport::Ended(_)))
                && now_ms >= check.next_poll_ms
                && now_ms < check.deadline_ms
                && !self.snapshot.pending_cancels.contains_key(job)
            {
                if let Some(lease) = self.snapshot.leases.get(job) {
                    check.in_flight = true;
                    check.next_poll_ms = now_ms.saturating_add(LOST_GUEST_POLL_MS);
                    due.push((lease.tenant.clone(), job.clone()));
                }
            }
        }
        due
    }

    pub(crate) fn lost_check_reply(&mut self, job: &str, reply: Value, now_ms: u64) {
        if let Some(check) = self
            .lost_checks
            .get_mut(job)
            .filter(|check| check.in_flight && now_ms < check.deadline_ms)
        {
            check.report = Some(lost_report(job, reply));
            check.in_flight = false;
            check.next_poll_ms = now_ms.saturating_add(LOST_GUEST_POLL_MS);
        }
    }

    pub fn terminal_delivered(&mut self, job: &str, now_ms: u64) -> Result<(), Error> {
        if self.provider_managed {
            return Ok(());
        }
        let mut next = self.snapshot.clone();
        next.billing.entry(job.to_owned()).or_default().delivered = true;
        enqueue_usage(&mut next, now_ms);
        self.save(next)
    }
    pub fn host_settled_frames(&self, job: &str, from_seq: u64) -> Option<Vec<Value>> {
        let l = self.snapshot.leases.get(job)?;
        let b = self.snapshot.billing.get(job)?;
        let withdrawn = l.started_at_ms.is_none()
            && l.refusal == Some(crate::state::Refusal::Capacity)
            && self.snapshot.zero_usage.contains_key(job);
        // An upload interruption or queue-wait expiry before Run delivery has
        // a stored no-start terminal, not a guest result to fetch on reattach.
        let undelivered_refusal = !l.delivered
            && l.started_at_ms.is_none()
            && self.snapshot.zero_usage.contains_key(job)
            && b.terminal.as_ref().is_some_and(|terminal| {
                terminal["outcome"]["type"] == "refused_before_start"
                    && matches!(
                        terminal["outcome"]["reason"].as_str(),
                        Some("transfer_interrupted" | "queue_wait_exceeded")
                    )
                    && terminal["ran"] == "none"
            });
        let host_stop = self
            .snapshot
            .per_job
            .executions
            .get(job)
            .and_then(|e| e.evidence.as_ref())
            .is_some_and(|e| e.winner == Some(crate::state::settlement::Winner::HostStop));
        if !b.host_settled && !withdrawn && !host_stop && !undelivered_refusal {
            return None;
        }
        let mut frames = Vec::new();
        let seq = l.highest_seq.saturating_add(1);
        if b.host_settled && from_seq <= seq {
            frames.push(b.synthesized_output.clone()?);
        }
        frames.push(b.terminal.clone()?);
        frames.push(b.hosted_terminal.clone()?);
        Some(frames)
    }
    pub fn heartbeat(&self, now_ms: u64, free_mem_mib: u64, healthy: bool) -> Heartbeat {
        let heartbeat = self.heartbeat_unlogged(now_ms, free_mem_mib, healthy);
        self.log_job_memory(now_ms, heartbeat.free_mem_mib);
        heartbeat
    }

    pub(crate) fn reservation_active(&self) -> bool {
        self.settings.local_runner().is_some_and(|settings| {
            settings.report_reservation
                && settings.platform == crate::config::LocalPlatform::MacosArm64
        }) && self
            .local_runner_status
            .as_ref()
            .is_some_and(|s| s.hold_active())
    }

    /// The latest known end of the reservation that `reservation_active`
    /// reports. The broker refuses an end without a reservation.
    fn reservation_until_ms(&self) -> Option<u64> {
        self.local_runner_status
            .as_ref()
            .filter(|_| self.reservation_active())?
            .hold_expires_ms()
    }

    /// The heartbeat body without the memory log line. The broker loop builds
    /// one with a placeholder free-memory figure on every tick only to compare
    /// lifecycle state; logging that placeholder would record a false zero.
    pub fn heartbeat_unlogged(&self, now_ms: u64, free_mem_mib: u64, healthy: bool) -> Heartbeat {
        let host_draining = self.snapshot.draining || self.service_draining;
        let host_bound = self.snapshot.accept_until_ms.filter(|_| !host_draining);
        let (free_vcpus, free_mem_mib, healthy, draining, accept_until_ms) =
            if self.settings.local_runner().is_some() {
                let status = self.local_runner_status.as_ref();
                let placeable = status.filter(|_| !host_draining);
                let (free_vcpus, free_mem_mib) =
                    placeable.map_or((0, 0), |s| s.free_capacity(self.live_run_leases(None)));
                (
                    free_vcpus,
                    free_mem_mib,
                    status.is_some(),
                    host_draining || status.is_some_and(|s| s.draining),
                    host_bound
                        .into_iter()
                        .chain(placeable.and_then(|s| s.accept_until_ms()))
                        .min(),
                )
            } else {
                let dax_failed = self.snapshot.per_job.dax_failed;
                // While storage is low, the host refuses new leases, so the
                // broker must not see any free vCPUs here.
                let free_vcpus = if self.storage_refusing() || dax_failed {
                    0
                } else if matches!(self.settings, crate::config::HostSettings::PerJob(_)) {
                    self.job_free_vcpus(now_ms)
                } else {
                    0
                };
                (
                    free_vcpus,
                    if dax_failed { 0 } else { free_mem_mib },
                    healthy && !dax_failed,
                    host_draining,
                    host_bound,
                )
            };
        Heartbeat {
            free_vcpus,
            free_mem_mib,
            queued: self
                .snapshot
                .leases
                .open()
                .filter(|(_, l)| l.state == LeaseState::Reserved && !l.delivered)
                .count() as u64,
            warm: self.warm_workspaces(),
            running: self
                .snapshot
                .leases
                .open()
                .map(|(job, l)| RunningJob {
                    job_id: job.clone(),
                    state: match l.state {
                        LeaseState::Started => JobState::Started,
                        LeaseState::Admitted => JobState::Admitted,
                        _ => JobState::Reserved,
                    },
                    elapsed_ms: l.started_at_ms.map_or(0, |s| {
                        now_ms
                            .saturating_sub(s)
                            .min(l.claims.max_s.saturating_mul(1000))
                    }),
                })
                .collect(),
            healthy,
            draining,
            accept_until_ms,
            reservation_active: self.reservation_active(),
            reservation_until_ms: self.reservation_until_ms(),
            tenant_disk: Vec::new(),
            closed_gone: Vec::new(),
            revoked_ack: self
                .snapshot
                .revocations
                .iter()
                .filter(|(job, fence)| {
                    fence.listed
                        && self
                            .snapshot
                            .leases
                            .get(job)
                            .is_none_or(|lease| lease.state == LeaseState::Ended)
                })
                .take(motor_lease::REVOKED_LIMIT)
                .map(|(job, _)| job.clone())
                .collect(),
        }
    }
    pub fn queue_heartbeat(
        &mut self,
        host_id: &str,
        heartbeat: &Heartbeat,
        now_ms: u64,
    ) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        // Replace the unsigned snapshot. The sender signs its in-flight copy,
        // adding current erasure confirmations without storing them here.
        next.outbox.retain(|r| r.job.is_some());
        next.outbox.push(Request {
            path: format!("/v1/hosts/{host_id}/heartbeat"),
            body: serde_json::to_vec(heartbeat).map_err(std::io::Error::other)?,
            created_ms: now_ms,
            job: None,
        });
        next.last_alive = now_ms;
        self.save(next)
    }
    pub fn expire_outbox(&mut self, now_ms: u64) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        while next
            .outbox
            .first()
            .is_some_and(|r| now_ms.saturating_sub(r.created_ms) >= OUTBOX_MAX_AGE_MS)
        {
            let entry = next.outbox.remove(0);
            tracing::warn!(job_id = entry.job, "usage_outbox_expired");
            refuse_usage(&mut next, entry.job.as_deref(), "expired", now_ms);
            next.expired_outbox.push(entry);
        }
        if next.expired_outbox.len() != self.snapshot.expired_outbox.len() {
            self.save(next)?;
        }
        Ok(())
    }
    pub fn finish_request(
        &mut self,
        request: &Request,
        status: u16,
        reply: &Value,
    ) -> Result<bool, Error> {
        self.finish_request_at(request, status, reply, crate::server::unix_ms())
    }

    pub fn finish_request_at(
        &mut self,
        request: &Request,
        status: u16,
        reply: &Value,
        now_ms: u64,
    ) -> Result<bool, Error> {
        let revocations = if (200..300).contains(&status) && request.path.ends_with("/heartbeat") {
            if reply.get("revoked").is_some() {
                match motor_lease::heartbeat_revocations(
                    &serde_json::to_vec(reply).map_err(std::io::Error::other)?,
                ) {
                    Ok(revoked) => revoked,
                    Err(error) => {
                        tracing::warn!(reason = %error, "host_heartbeat_revocations_invalid");
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        if (200..300).contains(&status) && request.job.is_some() {
            let parsed = serde_json::from_value::<motor_lease::UsageReply>(reply.clone());
            if parsed.as_ref().is_err()
                || parsed
                    .as_ref()
                    .is_ok_and(|r| Some(&r.job_id) != request.job.as_ref())
            {
                return Ok(false);
            }
        }
        let final_error = matches!(
            (status, reply["error"].as_str()),
            (409, Some("usage_conflict" | "job_settled" | "job_conflict"))
                | (404, Some("job_unknown"))
        );
        if !(200..300).contains(&status) && !final_error {
            return Ok(false);
        }
        if let Some(job) = &request.job {
            let local = self
                .snapshot
                .billing
                .get(job)
                .and_then(|b| b.hosted_terminal.as_ref())
                .and_then(|h| h["billed_vcpu_ms"].as_u64());
            let moved = status == 409 && reply["error"] == "job_conflict";
            if moved {
                tracing::info!(job_id = job, "usage_ignored_after_replace");
            } else if status == 409
                || ((200..300).contains(&status) && local != reply["settled_vcpu_ms"].as_u64())
            {
                tracing::error!(
                    job_id = job,
                    host_vcpu_ms = local,
                    broker_vcpu_ms = reply["settled_vcpu_ms"].as_u64(),
                    "usage_billing_diverged"
                );
            }
            if final_error && !moved {
                tracing::warn!(
                    job_id = job,
                    status,
                    error = reply["error"].as_str(),
                    "usage_reconciliation_required"
                );
            }
        }
        let mut next = self.snapshot.clone();
        if (200..300).contains(&status) {
            if let Some(execution) = request
                .job
                .as_ref()
                .and_then(|job| next.per_job.executions.get_mut(job))
            {
                execution.usage_accepted_at_ms.get_or_insert(now_ms);
            }
        } else {
            // Only a final error gets here, and its report leaves the outbox
            // in this same save.
            let code = reply["error"].as_str().unwrap_or_default();
            refuse_usage(&mut next, request.job.as_deref(), code, now_ms);
        }
        if let Some(revocations) = revocations {
            for fence in next.revocations.values_mut() {
                fence.listed = false;
            }
            for revoked in revocations {
                if let Some(fence) = next.revocations.get_mut(&revoked.job_id) {
                    fence.until_ms = fence.until_ms.max(revoked.until_ms);
                    fence.listed = true;
                } else if next.revocations.len() < REVOCATION_CAP {
                    next.revocations.insert(
                        revoked.job_id.clone(),
                        crate::state::Revocation {
                            until_ms: revoked.until_ms,
                            listed: true,
                        },
                    );
                } else {
                    // No durable fence means no ack: the broker must keep waiting.
                    tracing::error!(job_id = %revoked.job_id, until_ms = revoked.until_ms,
                        cap = REVOCATION_CAP, "host_revocation_capacity_exhausted_not_acked");
                }
                if let Some(lease) = next.leases.get_mut(&revoked.job_id) {
                    lease.refusal = Some(Refusal::Auth);
                    lease.ignored = false;
                    if lease.state != LeaseState::Ended {
                        next.pending_cancels
                            .insert(revoked.job_id, lease.tenant.clone());
                    }
                }
            }
        }
        if (200..300).contains(&status) && request.path.ends_with("/heartbeat") {
            for job in reply["ignored"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if let Some(lease) = next.leases.get_mut(job) {
                    // Keep the revocation with the lease, beyond the run token's
                    // lifetime, so a restart cannot admit the old placement. A
                    // revoked job can be listed here too and stays revoked.
                    lease.ignored |= lease.refusal != Some(Refusal::Auth);
                    lease.refusal = Some(Refusal::Auth);
                    if lease.state != LeaseState::Ended {
                        next.pending_cancels
                            .insert(job.to_owned(), lease.tenant.clone());
                    }
                }
            }
        }
        #[cfg(unix)]
        if status == 200
            && request.path.ends_with("/heartbeat")
            && reply.get("deadlines").is_some()
            && matches!(self.settings, crate::config::HostSettings::PerJob(_))
        {
            crate::state::jobs::billing_window::confirm(&mut next, &request.body, reply);
        }
        if let Some(index) = next
            .outbox
            .iter()
            .position(|r| r.path == request.path && r.body == request.body)
        {
            next.outbox.remove(index);
        }
        self.save(next)?;
        Ok(true)
    }
    /// Runs a retention pass when one is due: every `RETENTION_INTERVAL_MS`,
    /// or again on the next tick while a full batch was deleted, so a backlog
    /// drains in bounded steps.
    pub fn retention_tick(&mut self, now_ms: u64) -> Result<usize, Error> {
        if self
            .snapshot
            .revocations
            .values()
            .any(|fence| fence.until_ms < now_ms)
        {
            let mut next = self.snapshot.clone();
            next.revocations.retain(|_, fence| fence.until_ms >= now_ms);
            self.save(next)?;
        }
        if now_ms < self.retention_due_ms {
            return Ok(0);
        }
        let pruned = self.prune_retention(now_ms)?;
        self.retention_due_ms = if pruned >= RETENTION_BATCH {
            now_ms
        } else {
            now_ms.saturating_add(RETENTION_INTERVAL_MS)
        };
        Ok(pruned)
    }
    /// Deletes the billing and lease records of up to `RETENTION_BATCH` jobs
    /// that finished more than `RECORD_RETENTION_MS` ago, and returns how
    /// many jobs it deleted. A job's records are its lease (which carries the
    /// account identifier), billing state, no-start report, pending cancel,
    /// and every outbox, set-aside or rejected usage request naming it.
    /// Expired replay nonces, old heartbeat requests kept only for diagnosis
    /// (they name no job), and obsolete tenant records without quarantine
    /// evidence go in the same pass.
    ///
    /// A job is kept, whatever its age, while it is unsettled: its lease has
    /// not ended, its usage report is computed but not yet queued, or a queued
    /// report is still inside its `OUTBOX_MAX_AGE_MS` retry window. It is also
    /// kept while its job token has not expired, because the lease record is
    /// what refuses a replay of that token.
    /// Per-job VM records also wait until their usage report has ended: the
    /// broker accepted it, or it will never be sent again (see
    /// `Execution::usage_ended_at_ms`). They remain alongside replay files for
    /// 24 hours plus the attach-token lifetime after the later of that moment
    /// and the job's end. This pass empties their replay but
    /// leaves the execution record and the replay's folder; the runtime deletes
    /// both once nothing needs them (see `Host::forgettable_executions`).
    ///
    /// The deletion is one ordinary snapshot save, so it is exactly as
    /// crash-safe as every other state change: the journal publishes the
    /// whole pruned snapshot with a synced write and rename, or nothing.
    pub fn prune_retention(&mut self, now_ms: u64) -> Result<usize, Error> {
        // Finished strictly before this instant means more than the
        // retention period ago. Before the epoch plus one period nothing is
        // old enough, and the saturated zero matches no finish time.
        let cutoff = now_ms.saturating_sub(RECORD_RETENTION_MS);
        let snapshot = &self.snapshot;
        let retrying: std::collections::BTreeSet<&str> = snapshot
            .outbox
            .iter()
            .filter(|r| now_ms.saturating_sub(r.created_ms) < OUTBOX_MAX_AGE_MS)
            .filter_map(|r| r.job.as_deref())
            .collect();
        let finished_at = |job: &str| -> Option<u64> {
            let lease = snapshot.leases.get(job);
            if let Some(lease) = lease {
                if lease.state != LeaseState::Ended
                    || lease.claims.exp.saturating_mul(1000) > now_ms
                {
                    return None;
                }
            }
            let billing = snapshot.billing.get(job);
            if retrying.contains(job) || billing.is_some_and(|b| b.usage.is_some() && !b.enqueued) {
                return None;
            }
            [
                lease.and_then(|l| l.ended_at_ms),
                billing.and_then(|b| b.ended_observed_ms),
                billing.and_then(|b| b.terminal_received_ms),
                snapshot.zero_usage.get(job).map(|u| u.ended_at_ms),
            ]
            .into_iter()
            .flatten()
            .max()
            .and_then(|end| {
                if let Some(execution) = snapshot.per_job.executions.get(job) {
                    let anchor = end.max(execution.usage_ended_at_ms()?);
                    (now_ms > anchor.saturating_add(REPLAY_RETENTION_MS)).then_some(end)
                } else {
                    Some(end)
                }
            })
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut expired = std::collections::BTreeSet::new();
        for job in snapshot
            .leases
            .keys()
            .chain(snapshot.billing.keys())
            .chain(snapshot.zero_usage.keys())
        {
            if expired.len() >= RETENTION_BATCH {
                break;
            }
            if seen.insert(job.as_str()) && finished_at(job).is_some_and(|end| end < cutoff) {
                expired.insert(job.clone());
            }
        }
        // A set-aside request goes with its job, or on its own age once no
        // record of its job is left (a heartbeat, or a job pruned earlier).
        let orphaned = |r: &Request| {
            r.job.as_ref().is_none_or(|job| {
                !snapshot.leases.contains_key(job)
                    && !snapshot.billing.contains_key(job)
                    && !snapshot.zero_usage.contains_key(job)
            })
        };
        let keep = |r: &Request| {
            !r.job.as_ref().is_some_and(|job| expired.contains(job))
                && !(orphaned(r) && r.created_ms < cutoff)
        };
        let now_s = now_ms / 1000;
        let mut next = Snapshot {
            remote_cache_write_blocked: snapshot.remote_cache_write_blocked,
            per_job: snapshot.per_job.clone(),
            revocations: snapshot
                .revocations
                .iter()
                .filter(|(_, fence)| fence.until_ms >= now_ms)
                .map(|(job, fence)| (job.clone(), fence.clone()))
                .collect(),
            leases: snapshot.leases.clone(),
            nonces: snapshot.nonces.clone(),
            vms: snapshot.vms.clone(),
            zero_usage: snapshot.zero_usage.clone(),
            pending_cancels: snapshot.pending_cancels.clone(),
            billing: snapshot.billing.clone(),
            outbox: snapshot
                .outbox
                .iter()
                .filter(|r| !r.job.as_ref().is_some_and(|job| expired.contains(job)))
                .cloned()
                .collect(),
            expired_outbox: snapshot
                .expired_outbox
                .iter()
                .filter(|r| keep(r))
                .cloned()
                .collect(),
            rejected_outbox: snapshot
                .rejected_outbox
                .iter()
                .filter(|r| keep(r))
                .cloned()
                .collect(),
            counter: snapshot.counter,
            last_alive: snapshot.last_alive,
            closed: snapshot.closed.clone(),
            draining: snapshot.draining,
            accept_until_ms: snapshot.accept_until_ms,
        };
        next.nonces.retain(|_, until| *until >= now_s);
        // A subject stays closed even if none of its jobs survive. Records of
        // removed VMs that an account shared stay too: removal only moved the
        // VM's data aside, and did not prove that it was deleted.
        next.closed.retain(|key, c| {
            crate::closure::account_closure_key(key)
                || c.quarantine.is_some()
                || c.removed_ms.is_none_or(|removed| removed >= cutoff)
        });
        for job in &expired {
            if let Some(execution) = next.per_job.executions.get_mut(job) {
                execution.final_replay_reservation_bytes = None;
                execution.replay_completion =
                    Some(crate::state::jobs::storage::ReplayCompletion::Quarantined);
            }
            next.leases.remove(job);
            next.billing.remove(job);
            next.zero_usage.remove(job);
            next.pending_cancels.remove(job);
        }
        let changed = !expired.is_empty()
            || next.nonces.len() != snapshot.nonces.len()
            || next.closed.len() != snapshot.closed.len()
            || next.outbox.len() != snapshot.outbox.len()
            || next.expired_outbox.len() != snapshot.expired_outbox.len()
            || next.rejected_outbox.len() != snapshot.rejected_outbox.len();
        if changed {
            #[cfg(unix)]
            if let Some(directory) = self.journal_directory() {
                for job in &expired {
                    if snapshot.per_job.executions.contains_key(job) {
                        crate::replay::remove(&directory, job).map_err(std::io::Error::other)?;
                    }
                }
            }
            self.save(next)?;
            tracing::info!(jobs = expired.len(), "billing_records_pruned");
        }
        Ok(expired.len())
    }
    /// Moves a request the broker can never accept out of the outbox into
    /// `rejected_outbox`, so it is kept for diagnosis but never resent.
    pub fn reject_request(&mut self, request: &Request) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        next.outbox
            .retain(|r| r.path != request.path || r.body != request.body);
        next.rejected_outbox.push(request.clone());
        let now_ms = crate::server::unix_ms();
        refuse_usage(&mut next, request.job.as_deref(), "rejected", now_ms);
        let excess = next
            .rejected_outbox
            .len()
            .saturating_sub(REJECTED_OUTBOX_LIMIT);
        next.rejected_outbox.drain(..excess);
        self.save(next)
    }
}

/// Notes that the runner did report the end of a job this host had already
/// settled as lost. The settled result stays.
pub(crate) fn log_settled_terminal(snapshot: &Snapshot, job: &str, now_ms: u64) {
    let Some(lease) = snapshot.leases.get(job) else {
        return;
    };
    let cap = lease
        .started_at_ms
        .unwrap_or(now_ms)
        .saturating_add(lease.claims.max_s.saturating_mul(1000));
    tracing::warn!(
        job_id = job,
        tenant = lease.tenant,
        delay_since_cap_ms = now_ms.saturating_sub(cap),
        "host_settled_runner_terminal_observed"
    );
}

pub(crate) fn settle_lost(
    lease: &mut crate::state::Lease,
    b: &mut JobBilling,
    end: u64,
    observed: u64,
) {
    lease.state = LeaseState::Ended;
    lease.ended_at_ms = Some(end);
    b.ended_observed_ms = Some(observed);
    b.terminal_live = true;
    b.host_settled = true;
    let seq = lease.highest_seq.saturating_add(1);
    b.synthesized_output = Some(
        json!({"type":"output", "seq":seq, "stream":"stdout", "bytes":"", "truncated_before_seq":seq}),
    );
    b.terminal = Some(
        json!({"type":"terminal", "job_id":lease.claims.jti, "outcome":{"type":"outcome_unknown"},
        "wall_ms":0, "queue_wait_ms":0, "bundle_bytes":0, "ran":"remote", "tree_hash":null, "workspace_changes":null}),
    );
}
/// Records that the usage report of `job` will not be sent again. The caller
/// removes it from the outbox in the same save.
fn refuse_usage(next: &mut Snapshot, job: Option<&str>, code: &str, now_ms: u64) {
    let Some(execution) = job.and_then(|job| next.per_job.executions.get_mut(job)) else {
        return;
    };
    if execution.usage_ended_at_ms().is_none() {
        execution.usage_refused = Some(crate::state::jobs::UsageRefused {
            code: code.to_owned(),
            at_ms: now_ms,
        });
    }
}

/// Ends the usage reports that left the outbox without a record of why, as
/// an earlier motor-host left them after a final error. Nothing will send
/// them again, so without an end these jobs would stay on the disk for good.
/// When they ended is unknown; counting from now keeps them no shorter than
/// any other job. Returns how many it found.
fn end_unrecorded_usage(next: &mut Snapshot, now_ms: u64) -> usize {
    let queued: std::collections::BTreeSet<&str> = next
        .outbox
        .iter()
        .filter_map(|request| request.job.as_deref())
        .collect();
    let jobs: Vec<String> = next
        .per_job
        .executions
        .iter()
        .filter(|(job, execution)| {
            execution.ended
                && execution.usage_ended_at_ms().is_none()
                && !queued.contains(job.as_str())
                && match next.billing.get(job) {
                    // Not queued yet: the next billing tick queues it.
                    Some(billing) => billing.enqueued,
                    None => !next.leases.contains_key(job),
                }
        })
        .map(|(job, _)| job.clone())
        .collect();
    for job in &jobs {
        refuse_usage(next, Some(job.as_str()), "unrecorded", now_ms);
    }
    jobs.len()
}

fn enqueue_usage(next: &mut Snapshot, now_ms: u64) {
    let due: Vec<String> = next
        .billing
        .open()
        .filter(|(_, b)| {
            b.usage.is_some()
                && !b.enqueued
                && (b.delivered
                    || b.ended_observed_ms
                        .is_some_and(|e| now_ms >= e.saturating_add(DELIVERY_GRACE_MS)))
        })
        .map(|(job, _)| job.clone())
        .collect();
    for job in &due {
        let b = next.billing.get_mut(job).expect("listed billing");
        let usage = b.usage.as_ref().expect("listed usage");
        let host = &next.leases[job].claims.placement.host;
        next.outbox.push(Request {
            path: format!("/v1/hosts/{host}/usage"),
            body: serde_json::to_vec(usage).expect("usage serialization"),
            created_ms: now_ms,
            job: Some(job.clone()),
        });
        b.enqueued = true;
    }
}

pub fn sign_request(
    host: &mut Host,
    host_id: &str,
    request: &Request,
    now_ms: u64,
    key: &ed25519_dalek::SigningKey,
) -> anyhow::Result<HostHeaders> {
    let counter = host.reserve_counter()?;
    Ok(HostHeaders::sign(
        host_id,
        "POST",
        &request.path,
        &request.body,
        now_ms,
        counter,
        key,
    )?)
}
