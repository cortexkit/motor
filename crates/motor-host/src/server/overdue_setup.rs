//! Runners whose preparation of a job was told to stop but still runs.
//!
//! Such a runner accepts no job, and only it knows. It reports the fact as a
//! lifecycle event and repeats the report while it lasts, so nothing here needs
//! to survive a restart. A Boat sandbox stops being offered. A job VM is
//! stopped, because it serves no other job and can't end itself while its
//! preparation runs.
use super::*;

/// A sandbox runner repeats its report every minute. When reports stop without
/// an all-clear, the runner was restarted and its preparation with it.
const REPORT_TTL_MS: u64 = 150_000;

/// How long to wait for the record that says how the job ended before its VM is
/// stopped. Stopping the VM earlier would leave the caller without the reason.
const TERMINAL_WAIT_MS: u64 = 15_000;

#[derive(Default)]
pub(super) struct OverdueSetups(Mutex<BTreeMap<String, Reported>>);

struct Reported {
    first_ms: u64,
    last_ms: u64,
}

impl Runtime {
    /// Reads one lifecycle event. `vm` names the job VM, or the tenant of a
    /// runner that serves several jobs.
    pub(crate) fn observe_overdue_setup(
        &self,
        vm: &str,
        event: &motor_protocol::TenantEvent,
        now_ms: u64,
    ) {
        let Some((setup, overdue)) = event
            .setup
            .as_ref()
            .and_then(|setup| setup.overdue.map(|overdue| (setup, overdue)))
        else {
            return;
        };
        let mut reports = self.overdue_setups.0.lock().expect("overdue setups");
        if !overdue {
            if reports.remove(vm).is_some() {
                tracing::info!(tenant = vm, jti = ?event.jti, "overdue_setup_returned");
            }
            return;
        }
        let reported = reports.entry(vm.to_owned()).or_insert_with(|| {
            tracing::warn!(tenant = vm, jti = ?event.jti, step = setup.phase,
                elapsed_ms = setup.elapsed_ms, "overdue_setup_reported");
            Reported {
                first_ms: now_ms,
                last_ms: now_ms,
            }
        });
        reported.last_ms = now_ms;
    }

    /// Whether this sandbox's runner refuses every job because of a
    /// preparation that doesn't stop.
    pub(crate) fn has_overdue_setup(&self, now_ms: u64) -> bool {
        let mut reports = self.overdue_setups.0.lock().expect("overdue setups");
        reports.retain(|_, reported| now_ms.saturating_sub(reported.last_ms) < REPORT_TTL_MS);
        !reports.is_empty()
    }

    /// Stops the VMs of jobs whose preparation doesn't stop. A failed stop is
    /// tried again on the next tick.
    pub(super) fn stop_overdue_setups(&self, now_ms: u64) -> Result<()> {
        let due: Vec<String> = {
            let host = self.host.lock().expect("host lock");
            let mut reports = self.overdue_setups.0.lock().expect("overdue setups");
            let open = |job: &str| {
                host.snapshot
                    .per_job
                    .executions
                    .get(job)
                    .filter(|execution| {
                        !execution.ended
                            && execution
                                .evidence
                                .as_ref()
                                .is_none_or(|evidence| evidence.exit.is_none())
                    })
            };
            reports.retain(|job, _| open(job).is_some());
            reports
                .iter()
                .filter(|(job, reported)| {
                    let settled = open(job)
                        .and_then(|execution| execution.evidence.as_ref())
                        .is_some_and(|evidence| evidence.winner.is_some());
                    settled || now_ms.saturating_sub(reported.first_ms) >= TERMINAL_WAIT_MS
                })
                .map(|(job, _)| job.clone())
                .collect()
        };
        for job in due {
            tracing::warn!(jti = job, "job_vm_stopped_for_overdue_setup");
            self.stop_job(&job, false, true)?;
            self.overdue_setups
                .0
                .lock()
                .expect("overdue setups")
                .remove(&job);
        }
        Ok(())
    }
}
