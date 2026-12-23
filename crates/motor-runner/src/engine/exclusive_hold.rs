use super::{paths, tenant_admission::VM_VCPUS, Config, Inner, JobState, Mutex, Run, Runner, Uuid};
use crate::hold::{Snapshot, State};

// Staging and boot on a busy host can take several minutes. Budget for
// those slower starts when deciding whether another job fits.
const SETUP_MARGIN_MS: u64 = 5 * 60 * 1_000;

// Leave the macOS hold owner time to work before the hold expires.
const MACOS_HOLD_WORK_MARGIN_MS: u64 = 30 * 60 * 1_000;

#[derive(serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum VmHoldStatus {
    Granted {
        expires_ms: u64,
    },
    Waiting {
        accept_until_ms: u64,
        expires_ms: u64,
    },
}

fn deadline_ms(start_ms: u64, timeout_s: u64) -> Option<u64> {
    start_ms.checked_add(timeout_s.checked_mul(1_000)?)
}

fn hold_commitments(inner: &Inner) -> Result<(Option<u64>, u32), Option<String>> {
    let mut committed_end_ms = None;
    let mut weight = 0u32;
    for job in inner.jobs.values().filter(|job| job.terminal.is_none()) {
        // An upload, queued job or setup in flight already has a claim on
        // a slot but no start time. Don't queue more work behind it.
        if job.state != JobState::Running || job.base {
            return Err(None);
        }
        let timeout = job
            .request
            .as_ref()
            .and_then(|request| request.timeout)
            .ok_or_else(|| Some("a running job has no time limit".into()))?;
        let start = job.started_ms.ok_or(None)?;
        let end = deadline_ms(start, timeout)
            .ok_or_else(|| Some("a running job's deadline is out of range".into()))?;
        committed_end_ms = Some(committed_end_ms.map_or(end, |other: u64| other.max(end)));
        weight = weight.saturating_add(job.weight);
    }
    Ok((committed_end_ms, weight))
}

#[derive(Default)]
pub(super) struct RunHoldCheck {
    detail: Option<String>,
    fit: Option<(u64, u64)>,
}

impl RunHoldCheck {
    pub(super) fn refusal_detail(&self) -> &str {
        self.detail.as_deref().unwrap_or("runner_draining")
    }

    pub(super) fn log_fit(&self, job_id: Uuid) {
        if let Some((latest_end_ms, committed_end_ms)) = self.fit {
            tracing::info!(%job_id, latest_end_ms, committed_end_ms, "job admitted while a hold is pending");
        }
    }
}

impl Config {
    pub(super) fn exclusive_hold(&self) -> Option<Mutex<State>> {
        #[cfg(test)]
        let paths = self.macos_hold_paths.clone();
        #[cfg(not(test))]
        let paths = None;
        #[cfg(unix)]
        if let Some(vm) = &self.macos {
            return Some(Mutex::new(State::new(vm.hold_window, paths)));
        }
        #[cfg(any(windows, test))]
        if let Some(window) = self.windows.as_ref().and_then(|vm| vm.hold_window) {
            return Some(Mutex::new(State::new(Some(window), paths)));
        }
        None
    }

    fn hold_blocked_by_backend(&self) -> bool {
        // A failed Hyper-V cleanup may leave a VM running. Withhold the grant
        // until cleanup succeeds, even if the hold expires without a grant.
        self.backend_degraded()
            || (self.windows_instance() && self.windows_runtime.cleanup_in_progress())
    }

    fn hold_workspace_busy(&self, _workspace: &str, _job_id: Uuid) -> bool {
        #[cfg(unix)]
        if self.macos_instance() {
            return self.macos_runtime.workspace_busy(_workspace, _job_id);
        }
        false
    }
}

impl Runner {
    pub(super) fn granted_hold_refuses(&self, record: bool) -> bool {
        self.core
            .hold
            .as_ref()
            .is_some_and(|hold| hold.lock().unwrap().granted_refusal(self.now(), record))
    }

    pub(super) fn vm_hold_status(&self, inner: &Inner, now: u64) -> Option<VmHoldStatus> {
        let (granted, expires_ms) = self.core.hold.as_ref()?.lock().unwrap().granted(now)?;
        Some(if granted {
            VmHoldStatus::Granted { expires_ms }
        } else {
            let accept_until_ms = hold_commitments(inner)
                .ok()
                .and_then(|(end, _)| end)
                .map_or(now, |end| end.saturating_sub(SETUP_MARGIN_MS));
            VmHoldStatus::Waiting {
                accept_until_ms,
                expires_ms,
            }
        })
    }

    pub(super) fn observe_hold(&self) -> Option<Snapshot> {
        self.core
            .hold
            .as_ref()
            .map(|hold| hold.lock().unwrap().observe(self.now()))
    }

    pub(super) fn refresh_hold(&self, inner: &Inner, snapshot: Option<Snapshot>) {
        if let (Some(hold), Some(snapshot)) = (&self.core.hold, snapshot) {
            let idle = inner.jobs.values().all(|job| job.terminal.is_some())
                && inner.starting.is_empty()
                && inner.reserved.is_empty()
                && inner.preparing.is_empty()
                && inner.admitting.is_empty()
                && inner.admission_saves.is_empty()
                && inner.terminal_saves.is_empty()
                && inner.base_finishes.is_empty()
                && inner.base_settling.is_empty()
                && inner.finalizing.is_empty()
                && !self.core.config.hold_blocked_by_backend()
                && self.core.quarantined.is_empty();
            hold.lock().unwrap().apply(self.now(), idle, snapshot);
        }
    }

    pub(super) fn hold_status(&self) -> Option<String> {
        self.observe_hold()?;
        self.core.hold.as_ref()?.lock().unwrap().status(self.now())
    }

    pub(super) fn hold_run_refusal(
        &self,
        inner: &Inner,
        request: &Run,
        final_check: Option<&mut RunHoldCheck>,
    ) -> Option<String> {
        let mut hold = self.core.hold.as_ref()?.lock().unwrap();
        let now = self.now();
        let mut check = RunHoldCheck::default();
        let refusal = hold.admission_refusal(now, final_check.is_some(), |hold_expires_ms| {
            match self.pending_hold_fit(inner, request, now, hold_expires_ms) {
                Ok(fit) => {
                    check.fit = Some(fit);
                    true
                }
                Err(detail) => {
                    check.detail = detail.map(|detail| format!("runner_draining: {detail}"));
                    false
                }
            }
        });
        if let Some(final_check) = final_check {
            *final_check = check;
        }
        refusal
    }

    fn pending_hold_fit(
        &self,
        inner: &Inner,
        request: &Run,
        now: u64,
        hold_expires_ms: u64,
    ) -> Result<(u64, u64), Option<String>> {
        let (committed_end_ms, weight) = hold_commitments(inner)?;
        let committed_end_ms = committed_end_ms.ok_or(None)?;
        let timeout = request
            .timeout
            .ok_or_else(|| Some("this job has no time limit".into()))?;
        let latest_end_ms = deadline_ms(now, timeout)
            .and_then(|end| end.checked_add(SETUP_MARGIN_MS))
            .ok_or_else(|| Some("this job's deadline with setup is out of range".into()))?;
        if latest_end_ms > committed_end_ms {
            return Err(Some(format!(
                "this job would end after the running jobs (latest end {latest_end_ms}, committed end {committed_end_ms}; Unix ms)"
            )));
        }

        let config = &self.core.config;
        if config.macos_instance()
            && latest_end_ms
                .checked_add(MACOS_HOLD_WORK_MARGIN_MS)
                .is_none_or(|end_with_margin| end_with_margin > hold_expires_ms)
        {
            return Err(Some(format!(
                "this job would end less than 30 minutes before the hold expires (latest end {latest_end_ms}, hold expires {hold_expires_ms}; Unix ms)"
            )));
        }

        let workspace = paths::request(request).caller_workspace_key.text();
        if weight.saturating_add(VM_VCPUS) > config.max_weight
            || !inner.admission_saves.is_empty()
            || inner.restoring_reserve
            || !inner.starting.is_empty()
            || Self::occupied(inner, workspace)
            || Self::siblings_blocked(inner, &request.siblings)
            || config.hold_workspace_busy(workspace, request.job_id)
            || config.hold_blocked_by_backend()
            || !self.core.quarantined.is_empty()
        {
            return Err(None);
        }
        Ok((latest_end_ms, committed_end_ms))
    }
}
