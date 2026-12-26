//! Durable first-writer settlement and helper exit receipts for job VMs.
use super::{Error, Host, LeaseState, Refusal, Snapshot};
use anyhow::Context;
use motor_lease::{memory_limit_mib, OomKill, Usage, UsageOutcome};
#[cfg(unix)]
use motor_vm_helper::job::ExitReport;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Evidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winner: Option<Winner>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Stop>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<Receipt>,
    #[serde(skip_serializing_if = "is_false")]
    pub acknowledged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gone_at_ms: Option<u64>,
    /// The last moment at which an earlier motor-host observed this job, or the
    /// end that it observed. Set at the start of motor-host and removed once the
    /// job is seen running again. While it is there, nobody knows what the job did
    /// since, and it is the end to bill. Heartbeats and restarts don't move it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_known_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<motor_protocol::MemorySample>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unclean_stop: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_inputs: Option<UsageInputs>,
    #[serde(skip_serializing_if = "is_false")]
    pub evidence_expired: bool,
}
fn is_false(value: &bool) -> bool {
    !value
}

impl Evidence {
    // A deadline records a host winner and unclean intent without adding a
    // new persisted stop cause. Retry until the helper proves the VM exited.
    #[cfg(unix)]
    pub(crate) fn hard_stop_pending(&self) -> bool {
        self.exit.is_none()
            && (self.stop.is_some()
                || (self.winner == Some(Winner::HostStop) && self.unclean_stop == Some(true)))
    }
}

/// Outcome and observed measurements frozen with the winner. Egress is supplied
/// only by the helper receipt before the single broker usage body is built.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct UsageInputs {
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    pub outcome: UsageOutcome,
    pub mem_peak_mib: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "nullable_measurement"
    )]
    pub mem_working_peak_mib: Option<Option<u64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "nullable_measurement"
    )]
    pub mem_over_mib_ms: Option<Option<u64>>,
    pub oom_kill: Option<OomKill>,
}
fn nullable_measurement<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<u64>>, D::Error> {
    Option::<u64>::deserialize(d).map(Some)
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Winner {
    Guest,
    HostStop,
    Exit,
    EvidenceExpired,
}
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopCause {
    HostPressure,
    HostOom,
}
impl StopCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HostPressure => "host_pressure",
            Self::HostOom => "host_oom",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Stop {
    pub cause: StopCause,
    pub at_ms: u64,
}
// Durable records tolerate later field additions.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Receipt {
    pub job_id: String,
    pub oom_kill: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_bytes: Option<u64>,
}
impl Receipt {
    #[cfg(unix)]
    pub fn report(&self) -> ExitReport {
        ExitReport {
            job_id: self.job_id.clone(),
            oom_kill: self.oom_kill,
            egress_bytes: self.egress_bytes,
        }
    }
}

impl Host {
    /// The guest has told everything from the time before this connection, and the
    /// job hasn't ended. So the host observes it again, and its end is billed as the
    /// host sees it.
    #[cfg(unix)]
    pub(crate) fn job_observed_again(&mut self, job: &str) -> Result<(), Error> {
        let open = self
            .snapshot
            .leases
            .get(job)
            .is_some_and(|lease| lease.state != LeaseState::Ended);
        let bounded = self
            .snapshot
            .per_job
            .executions
            .get(job)
            .and_then(|execution| execution.evidence.as_ref())
            .is_some_and(|evidence| evidence.last_known_ms.is_some());
        if !open || !bounded {
            return Ok(());
        }
        let mut next = self.snapshot.clone();
        forget_last_known(&mut next, job);
        self.save(next)
    }

    /// The end to bill for a job whose end the host learns of at `now_ms`. What the
    /// guest says about its run time is never an input to the bill, so this is the
    /// same whichever of its reports comes first.
    pub(super) fn job_end_ms(&self, job: &str, now_ms: u64) -> u64 {
        self.snapshot
            .per_job
            .executions
            .get(job)
            .and_then(|execution| execution.evidence.as_ref())
            .and_then(|evidence| evidence.last_known_ms)
            .map_or(now_ms, |known| known.min(now_ms))
    }

    pub fn job_started(&mut self, job: &str, now_ms: u64) -> anyhow::Result<()> {
        let mut next = self.snapshot.clone();
        let execution = next
            .per_job
            .executions
            .get(job)
            .ok_or(Error::Refused(Refusal::Auth))
            .context("job start missing execution")?;
        if execution
            .evidence
            .as_ref()
            .is_some_and(|e| e.winner.is_some())
        {
            return Ok(());
        }
        let lease = next
            .leases
            .get_mut(job)
            .ok_or(Error::Refused(Refusal::Auth))
            .context("job start missing lease")?;
        if !lease.delivered {
            return Err(Error::Refused(Refusal::Auth)).context("job start before Run delivery");
        }
        if lease.state == LeaseState::Ended {
            // Lifecycle events and replay frames use separate connections. A
            // lifecycle terminal can end the lease before replay delivers the
            // Started we already observed. Keep it in replay without reopening
            // the lease or changing the lifecycle's billing observation. A
            // decision to ignore the run doesn't revoke access to its output.
            if (lease.refusal.is_none() || lease.ignored)
                && lease.started_at_ms.is_some()
                && next.billing.get(job).is_some_and(|b| {
                    b.ended_observed_ms.is_some() && b.terminal.is_none() && !b.host_settled
                })
            {
                return Ok(());
            }
            return Err(Error::Refused(Refusal::Auth)).context("job start after lease end");
        }
        lease.state = LeaseState::Started;
        lease.started_at_ms.get_or_insert(now_ms);
        next.billing.entry(job.into()).or_default().started_live = true;
        self.save(next).context("record job start")
    }
    pub fn job_stop_intent(&mut self, job: &str, unclean: bool) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        let e = next
            .per_job
            .executions
            .get_mut(job)
            .ok_or(Error::Refused(Refusal::Auth))?;
        // A clean intent, recorded when the guest is told to end its own VM,
        // never masks a later forced stop: unclean only ever wins.
        let stop = &mut e.evidence.get_or_insert_with(Default::default).unclean_stop;
        *stop = Some(stop.unwrap_or(false) || unclean);
        if unclean {
            super::jobs::have::invalidate(&mut next, job);
            super::jobs::recovery::quarantine(&mut next, job);
        }
        self.save(next)
    }
    pub fn job_memory_sample(&mut self, sample: motor_protocol::MemorySample) -> Result<(), Error> {
        let job = sample.jti.to_string();
        let mut next = self.snapshot.clone();
        let execution = next
            .per_job
            .executions
            .get_mut(&job)
            .ok_or(Error::Refused(Refusal::Auth))?;
        let evidence = execution.evidence.get_or_insert_with(Default::default);
        if evidence.winner.is_some() {
            return Ok(());
        }
        evidence.memory = Some(sample);
        self.save(next)
    }

    /// The caller must commit this record before asking the helper to stop.
    pub fn job_host_stop(&mut self, job: &str, cause: StopCause, now_ms: u64) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        let execution = next
            .per_job
            .executions
            .get_mut(job)
            .ok_or(Error::Refused(Refusal::Auth))?;
        let end_ms = self.job_end_ms(job, now_ms);
        let evidence = execution.evidence.get_or_insert_with(Default::default);
        if evidence.stop.is_none() {
            evidence.stop = Some(Stop {
                cause,
                at_ms: now_ms,
            });
        }
        if evidence.winner.is_none() {
            evidence.winner = Some(Winner::HostStop);
            settle_stop(&mut next, job, cause, end_ms, now_ms);
            defer_usage(&mut next, job);
        }
        super::jobs::have::invalidate(&mut next, job);
        super::jobs::recovery::quarantine(&mut next, job);
        self.save(next)?;
        tracing::warn!(jti = job, cause = cause.as_str(), "job_host_stop");
        Ok(())
    }

    /// A deadline says why the host is tearing down the VM, not how the
    /// command ended. Keep the existing winner and receipt rules for billing.
    #[cfg(unix)]
    pub(crate) fn job_deadline_stop(
        &mut self,
        job: &str,
        detail: &str,
        now_ms: u64,
    ) -> Result<bool, Error> {
        let mut next = self.snapshot.clone();
        let execution = next
            .per_job
            .executions
            .get_mut(job)
            .ok_or(Error::Refused(Refusal::Auth))?;
        if execution.ended {
            return Ok(false);
        }
        let evidence = execution.evidence.get_or_insert_with(Default::default);
        let first_stop = evidence.unclean_stop != Some(true);
        evidence.unclean_stop = Some(true);
        if evidence.winner.is_none() {
            evidence.winner = Some(Winner::HostStop);
            settle_failure(&mut next, job, self.job_end_ms(job, now_ms), now_ms);
            let billing = next.billing.entry(job.into()).or_default();
            let terminal = billing.terminal.get_or_insert_with(|| {
                json!({"type":"terminal","job_id":job,
                    "outcome":{"type":"refused_before_start","reason":"internal_failure"},
                    "wall_ms":0,"queue_wait_ms":0,"bundle_bytes":0,"ran":"none",
                    "tree_hash":null,"workspace_changes":null})
            });
            terminal["refusal_detail"] = detail.into();
            defer_usage(&mut next, job);
        }
        super::jobs::have::invalidate(&mut next, job);
        super::jobs::recovery::quarantine(&mut next, job);
        self.save(next)?;
        Ok(first_stop)
    }

    /// Sync the full receipt and settlement together before acknowledging the helper.
    #[cfg(unix)]
    pub fn job_exit_received(&mut self, report: &ExitReport, now_ms: u64) -> Result<bool, Error> {
        let mut next = self.snapshot.clone();
        let Some(execution) = next.per_job.executions.get_mut(&report.job_id) else {
            return Ok(false);
        };
        let end_ms = self.job_end_ms(&report.job_id, now_ms);
        let evidence = execution.evidence.get_or_insert_with(Default::default);
        if let Some(receipt) = &evidence.exit {
            return Ok(receipt.report() == *report);
        }
        evidence.exit = Some(Receipt {
            job_id: report.job_id.clone(),
            oom_kill: report.oom_kill,
            egress_bytes: report.egress_bytes,
        });
        if report.oom_kill > 0 {
            if evidence.stop.is_none() {
                evidence.stop = Some(Stop {
                    cause: StopCause::HostOom,
                    at_ms: now_ms,
                });
            }
            if evidence.winner.is_none() {
                evidence.winner = Some(Winner::HostStop);
                settle_stop(
                    &mut next,
                    &report.job_id,
                    StopCause::HostOom,
                    end_ms,
                    now_ms,
                );
            }
        } else if evidence.winner.is_none() {
            evidence.winner = Some(Winner::Exit);
            settle_failure(&mut next, &report.job_id, end_ms, now_ms);
        }
        defer_usage(&mut next, &report.job_id);
        finalize_usage(&mut next, &report.job_id);
        let clean = next.per_job.executions[&report.job_id]
            .evidence
            .as_ref()
            .is_some_and(|e| e.unclean_stop == Some(false))
            && report.oom_kill == 0;
        if !clean
            && !next.per_job.executions[&report.job_id]
                .evidence
                .as_ref()
                .is_some_and(|e| e.evidence_expired)
        {
            super::jobs::have::invalidate(&mut next, &report.job_id);
            super::jobs::recovery::quarantine(&mut next, &report.job_id);
        }
        self.save(next)?;
        if report.oom_kill > 0 {
            tracing::warn!(
                jti = report.job_id,
                cause = "host_oom",
                oom_kill = report.oom_kill,
                "job_host_stop"
            );
        }
        Ok(true)
    }

    #[cfg(unix)]
    pub fn job_exit_acknowledged(&mut self, report: &ExitReport) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        let evidence = next
            .per_job
            .executions
            .get_mut(&report.job_id)
            .and_then(|e| e.evidence.as_mut())
            .ok_or(Error::Refused(Refusal::Auth))?;
        if evidence.exit.as_ref().is_none_or(|r| r.report() != *report) {
            return Err(Error::Refused(Refusal::Auth));
        }
        if evidence.acknowledged {
            return Ok(());
        }
        evidence.acknowledged = true;
        self.save(next)
    }

    /// Absence is timed from the first host observation, never from VM start or
    /// the previous host's last-alive clock. Persist it across another restart.
    pub fn job_vmm_gone(&mut self, job: &str, now_ms: u64) -> Result<(), Error> {
        let super::super::config::HostSettings::PerJob(settings) = &self.settings else {
            return Ok(());
        };
        let bound = settings.exit_evidence_bound_ms;
        let mut next = self.snapshot.clone();
        let execution = next
            .per_job
            .executions
            .get_mut(job)
            .ok_or(Error::Refused(Refusal::Auth))?;
        let end_ms = self.job_end_ms(job, now_ms);
        let evidence = execution.evidence.get_or_insert_with(Default::default);
        if evidence.exit.is_some() {
            return Ok(());
        }
        let first = *evidence.gone_at_ms.get_or_insert(now_ms);
        let expired = now_ms >= first.saturating_add(bound);
        let new_gap = expired && !evidence.evidence_expired;
        if new_gap {
            evidence.evidence_expired = true;
            if evidence.winner.is_none() {
                evidence.winner = Some(Winner::EvidenceExpired);
                settle_failure(&mut next, job, end_ms, now_ms);
            }
            defer_usage(&mut next, job);
            finalize_usage(&mut next, job);
        }
        // Within the bound a missing receipt is only collection lag (exit
        // reports are polled, VMM liveness is checked every tick); the receipt
        // then decides whether the disk needs recovery. Without one by the
        // bound, the disk's state is unknown.
        if expired {
            super::jobs::have::invalidate(&mut next, job);
            super::jobs::recovery::quarantine(&mut next, job);
        }
        self.save(next)?;
        if new_gap {
            tracing::warn!(jti = job, first_gone_ms = first, "job_exit_evidence_gap");
        }
        Ok(())
    }

    pub(crate) fn receive_job_terminal(
        &mut self,
        job: &str,
        mut frame: Value,
        now_ms: u64,
        live: bool,
    ) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        super::jobs::have::transfer_terminal(&mut next, job, &frame);
        let execution = &next.per_job.executions[job];
        let replace_gap = execution
            .evidence
            .as_ref()
            .is_some_and(|e| e.winner == Some(Winner::EvidenceExpired) && e.stop.is_none())
            && execution.replay_completion.is_none()
            && execution.usage_accepted_at_ms.is_none()
            && next
                .billing
                .get(job)
                .is_none_or(|b| !b.delivered && !b.enqueued);
        let evidence = next
            .per_job
            .executions
            .get_mut(job)
            .unwrap()
            .evidence
            .get_or_insert_with(Default::default);
        if evidence.winner.is_some() && !replace_gap {
            return Ok(());
        }
        if replace_gap {
            // A gap is provisional only until replay or billing commits its
            // outcome. Never replace a terminal the caller could already see.
            evidence.usage_inputs = None;
            let b = next.billing.entry(job.into()).or_default();
            b.usage = None;
            b.hosted_terminal = None;
            b.host_settled = false;
            b.synthesized_output = None;
        }
        // A guest can report its own job limit, but cannot attest a host stop.
        if matches!(
            frame["oom_kill"]["cause"].as_str(),
            Some("host_pressure" | "host_oom")
        ) {
            frame
                .as_object_mut()
                .map(|object| object.remove("oom_kill"));
        }
        evidence.winner = Some(Winner::Guest);
        let lease = next
            .leases
            .get_mut(job)
            .ok_or(Error::Refused(Refusal::Auth))?;
        lease.state = LeaseState::Ended;
        lease.ended_at_ms = Some(self.job_end_ms(job, now_ms));
        let memory = evidence.memory.as_ref();
        if frame["mem_over_mib_ms"].as_u64().is_none() {
            if let Some(over) = memory.and_then(|s| s.mem_over_mib_ms).flatten() {
                frame["mem_over_mib_ms"] = over.into();
            }
        }
        let sampled_peak = memory.and_then(|s| s.mem_working_peak_mib);
        let b = next.billing.entry(job.into()).or_default();
        b.terminal_received_ms = Some(now_ms);
        b.ended_observed_ms = Some(now_ms);
        b.terminal_live = live;
        b.mem_peak_mib = frame["mem_peak_mib"].as_u64().or(b.mem_peak_mib);
        b.mem_working_peak_mib = frame["mem_working_peak_mib"]
            .as_u64()
            .or(b.mem_working_peak_mib)
            .or(sampled_peak);
        b.terminal = Some(frame);
        crate::billing::finalize_ready(&mut next, now_ms);
        defer_usage(&mut next, job);
        finalize_usage(&mut next, job);
        self.save(next)
    }
}

pub(super) fn forget_last_known(next: &mut Snapshot, job: &str) {
    if let Some(evidence) = next
        .per_job
        .executions
        .get_mut(job)
        .and_then(|execution| execution.evidence.as_mut())
    {
        evidence.last_known_ms = None;
    }
}

/// Fixes, for each job that an earlier motor-host left undecided, the last moment
/// it was observed. A bound that is already there comes from an earlier outage in
/// which nobody has seen the job since, and stays.
pub(crate) fn bound_unobserved_jobs(next: &mut Snapshot, prior_alive_ms: u64, now_ms: u64) {
    let jobs: Vec<String> = next
        .per_job
        .executions
        .open()
        .filter(|(job, execution)| {
            execution.boot_started
                && next.leases.get(job).is_some_and(|lease| lease.delivered)
                && execution.evidence.as_ref().is_none_or(|evidence| {
                    evidence.winner.is_none() && evidence.last_known_ms.is_none()
                })
        })
        .map(|(job, _)| job.clone())
        .collect();
    for job in jobs {
        let lease = &next.leases[&job];
        let known = if lease.state == LeaseState::Ended {
            // The end itself was observed. Only the result is missing.
            lease.ended_at_ms
        } else {
            // Without a stored heartbeat no run time before now is proven.
            Some(prior_alive_ms)
                .filter(|at| *at != 0)
                .or(lease.started_at_ms)
        };
        let execution = next.per_job.executions.get_mut(&job).expect("listed job");
        execution
            .evidence
            .get_or_insert_with(Default::default)
            .last_known_ms = Some(known.unwrap_or(now_ms));
    }
}

pub(crate) fn defer_usage(next: &mut Snapshot, job: &str) {
    if next.per_job.executions[job]
        .evidence
        .as_ref()
        .is_some_and(|e| e.usage_inputs.is_some())
    {
        return;
    }
    let b = next.billing.entry(job.into()).or_default();
    if let Some(mut usage) = b.usage.take() {
        let claims = &next.leases[job].claims;
        // Guest telemetry is not authority to enlarge a bill. Use the signed
        // job cap and the host-observed, runtime-capped settlement interval,
        // never guest wall_ms or VM-wide resident memory.
        if let Some(limit) = memory_limit_mib(claims) {
            usage.mem_peak_mib = usage.mem_peak_mib.map(|peak| peak.min(limit));
            usage.mem_working_peak_mib = usage
                .mem_working_peak_mib
                .map(|peak| peak.map(|peak| peak.min(limit)));
            usage.mem_over_mib_ms = claims.mem_burst_mib.and(usage.mem_over_mib_ms).map(|over| {
                let possible = limit
                    .saturating_sub(claims.mem_mib)
                    .saturating_mul(usage.ended_at_ms.saturating_sub(usage.started_at_ms));
                over.map(|value| value.min(possible).min((1 << 53) - 1))
            });
        } else {
            tracing::warn!(jti = job, "job_memory_telemetry_refused_invalid_limit");
            usage.mem_peak_mib = None;
            usage.mem_working_peak_mib = None;
            usage.mem_over_mib_ms = None;
        }
        // Freeze billing inputs before discarding the private accounting
        // envelope. Stored/replayed caller terminals keep their original shape.
        if let Some(fields) = b.terminal.as_mut().and_then(Value::as_object_mut) {
            for name in ["mem_peak_mib", "mem_working_peak_mib", "mem_over_mib_ms"] {
                fields.remove(name);
            }
        }
        let evidence = next
            .per_job
            .executions
            .get_mut(job)
            .unwrap()
            .evidence
            .get_or_insert_with(Default::default);
        evidence.usage_inputs.get_or_insert(UsageInputs {
            started_at_ms: usage.started_at_ms,
            ended_at_ms: usage.ended_at_ms,
            outcome: usage.outcome,
            mem_peak_mib: usage.mem_peak_mib,
            mem_working_peak_mib: usage.mem_working_peak_mib,
            mem_over_mib_ms: usage.mem_over_mib_ms,
            oom_kill: usage.oom_kill,
        });
    }
}

pub(crate) fn finalize_usage(next: &mut Snapshot, job: &str) {
    let Some(evidence) = next.per_job.executions[job].evidence.as_ref() else {
        return;
    };
    if evidence.exit.is_none() && !evidence.evidence_expired {
        return;
    }
    let Some(inputs) = evidence.usage_inputs.as_ref() else {
        return;
    };
    let b = next.billing.entry(job.into()).or_default();
    if b.usage.is_some() {
        return;
    }
    let claims = &next.leases[job].claims;
    b.usage = Some(Usage {
        job_id: job.into(),
        vcpus: claims.vcpus,
        started_at_ms: inputs.started_at_ms,
        ended_at_ms: inputs.ended_at_ms,
        outcome: inputs.outcome,
        mem_peak_mib: inputs.mem_peak_mib,
        mem_working_peak_mib: inputs.mem_working_peak_mib,
        mem_over_mib_ms: inputs.mem_over_mib_ms,
        oom_kill: inputs.oom_kill,
        egress_bytes: if evidence.evidence_expired {
            None
        } else {
            evidence.exit.as_ref().and_then(|r| r.egress_bytes)
        },
    });
}

fn settle_stop(next: &mut Snapshot, job: &str, cause: StopCause, end_ms: u64, now_ms: u64) {
    if next.leases[job].started_at_ms.is_none() {
        settle_failure(next, job, end_ms, now_ms);
        return;
    }
    let start = next.leases[job].started_at_ms.unwrap();
    let sample = next.per_job.executions[job]
        .evidence
        .as_ref()
        .and_then(|e| e.memory.as_ref());
    let peak = sample.and_then(|s| s.mem_working_peak_mib);
    let over = sample.and_then(|s| s.mem_over_mib_ms).unwrap_or(None);
    let claims = &next.leases[job].claims;
    let Some(limit) = memory_limit_mib(claims) else {
        settle_failure(next, job, end_ms, now_ms);
        return;
    };
    let burst = claims.mem_burst_mib.is_some();
    let b = next.billing.entry(job.into()).or_default();
    b.terminal = Some(
        json!({"type":"terminal","job_id":job,"outcome":{"type":"signal","signal":9},"wall_ms":end_ms.saturating_sub(start),"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,"workspace_changes":null,"oom_kill":{"cause":cause.as_str()},"mem_peak_mib":null,"mem_working_peak_mib":peak,"mem_over_mib_ms":burst.then_some(over)}),
    );
    let fields = b.terminal.as_mut().unwrap().as_object_mut().unwrap();
    if !burst {
        fields.remove("mem_over_mib_ms");
    }
    // The mem_* fields above are the runner-to-host names that billing reads.
    // Callers decode the shared terminal record, whose memory fields have
    // their own names; set them too, as the runner does on its own terminals,
    // so a caller killed for host memory still sees its limit and peak.
    fields.insert("memory_stated_mib".into(), limit.into());
    if let Some(peak) = peak {
        fields.insert("memory_peak_working_mib".into(), peak.into());
    }
    b.terminal_live = true;
    b.terminal_received_ms = Some(now_ms);
    b.ended_observed_ms = Some(now_ms);
    let lease = next.leases.get_mut(job).unwrap();
    lease.state = LeaseState::Ended;
    lease.ended_at_ms = Some(end_ms);
    let end = end_ms
        .max(start)
        .min(start.saturating_add(lease.claims.max_s.saturating_mul(1000)));
    b.usage = Some(Usage {
        job_id: job.into(),
        vcpus: lease.claims.vcpus,
        started_at_ms: start,
        ended_at_ms: end,
        outcome: UsageOutcome::Signal,
        mem_peak_mib: None,
        mem_working_peak_mib: Some(peak),
        mem_over_mib_ms: burst.then_some(over),
        egress_bytes: next.per_job.executions[job]
            .evidence
            .as_ref()
            .and_then(|e| e.exit.as_ref())
            .and_then(|r| r.egress_bytes),
        oom_kill: Some(match cause {
            StopCause::HostPressure => OomKill::HostPressure,
            StopCause::HostOom => OomKill::HostOom,
        }),
    });
    b.hosted_terminal = Some(
        json!({"type":"hosted_terminal","job_id":job,"placement":format!("first_party/{}",lease.claims.placement.host),"billed_vcpu_ms":u64::from(lease.claims.vcpus).saturating_mul(end.saturating_sub(start)),"max_runtime_s":lease.claims.max_s}),
    );
}

pub(crate) fn settle_failure(next: &mut Snapshot, job: &str, end_ms: u64, now_ms: u64) {
    let lease = next.leases.get_mut(job).unwrap();
    if !lease.delivered {
        super::end_zero(next, job, now_ms, Some(Refusal::InternalFailure)).expect("known lease");
        crate::billing::finalize_ready(next, now_ms);
        return;
    }
    let b = next.billing.entry(job.into()).or_default();
    crate::billing::settle_lost(lease, b, end_ms, now_ms);
    // A lost job is billed for the time it was observed running, up to when
    // the host gave it up (see `job_end_ms` for an outage in between): never for its
    // whole requested runtime, which charged callers for our own failures
    // (a 16-vCPU job lost after about 90 s was billed 86,400 vCPU-s). With no
    // observed start nothing is billed.
    let start = lease.started_at_ms.unwrap_or(end_ms);
    let end = end_ms
        .max(start)
        .min(start.saturating_add(lease.claims.max_s.saturating_mul(1000)));
    b.usage = Some(Usage {
        job_id: job.into(),
        vcpus: lease.claims.vcpus,
        started_at_ms: start,
        ended_at_ms: end,
        outcome: UsageOutcome::Lost,
        mem_peak_mib: None,
        mem_working_peak_mib: None,
        mem_over_mib_ms: None,
        egress_bytes: None,
        oom_kill: None,
    });
    b.hosted_terminal = Some(
        json!({"type":"hosted_terminal","job_id":job,"placement":format!("first_party/{}",lease.claims.placement.host),"billed_vcpu_ms":u64::from(lease.claims.vcpus).saturating_mul(end.saturating_sub(start)),"max_runtime_s":lease.claims.max_s}),
    );
}
