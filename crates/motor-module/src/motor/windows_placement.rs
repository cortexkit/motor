use super::{open_for_request, Motor, PlacementQueue, WindowsMove};
use crate::transport::{Channel, Incoming};
use motor_protocol::{
    Frame, RefusalReason, RunnerStatusReply, Uuid, WithdrawOutcome, QUEUE_MOVE_REASON,
};
use std::{collections::BTreeMap, io, time::Duration};

pub(crate) const WINDOWS_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
pub(super) enum WindowsRunnerWait {
    Busy,
    Unreachable,
    Unavailable,
}

impl WindowsRunnerWait {
    pub(super) fn from_refusal(reason: &RefusalReason, detail: Option<&str>) -> Self {
        match reason {
            RefusalReason::RunnerFull => Self::Busy,
            RefusalReason::WorkspaceSetupFailed if windows_slot_busy(detail) => Self::Busy,
            RefusalReason::Unreachable => Self::Unreachable,
            _ => Self::Unavailable,
        }
    }
}

fn bounded_windows_slot_detail(reports: &str) -> String {
    const LIMIT: usize = 119;
    let mut detail = format!("waiting for a Windows runner ({reports})");
    if detail.len() > LIMIT {
        // Prefer dropping whole entries to cutting off a runner's state.
        let cutoff = detail.floor_char_boundary(LIMIT - "; ...)".len());
        if let Some(end) = detail[..cutoff].rfind("; ") {
            detail.truncate(end);
            detail.push_str("; ...)");
        } else {
            detail.truncate(cutoff);
            detail.push_str("...)");
        }
    }
    detail
}

impl PlacementQueue {
    pub(super) fn last_windows_runner(&self, configured: usize) -> Option<usize> {
        match &self.windows_memory {
            Some(memory) => memory.candidates.last().copied(),
            None => configured.checked_sub(1),
        }
    }

    pub(super) fn note_windows_wait(&mut self, index: Option<usize>, wait: WindowsRunnerWait) {
        if let Some(index) = index {
            self.windows_wait.insert(index, wait);
        }
    }
}

impl Motor {
    pub(super) fn windows_slot_wait_detail(
        &self,
        reports: BTreeMap<usize, WindowsRunnerWait>,
    ) -> Option<String> {
        if !reports.values().any(|wait| {
            matches!(
                wait,
                WindowsRunnerWait::Busy | WindowsRunnerWait::Unreachable
            )
        }) {
            return None;
        }
        let reports = reports
            .into_iter()
            .map(|(index, wait)| {
                let name = &self.config.windows_runners[index].name;
                let state = match wait {
                    WindowsRunnerWait::Busy => "busy",
                    WindowsRunnerWait::Unreachable => "not answering",
                    WindowsRunnerWait::Unavailable => "unavailable",
                };
                format!("{name} {state}")
            })
            .collect::<Vec<_>>()
            .join("; ");
        Some(bounded_windows_slot_detail(&reports))
    }

    pub(super) fn windows_placement_memory(
        &self,
        request: &motor_protocol::RunRequest,
    ) -> Option<u64> {
        request.memory_mib.filter(|_| {
            request.platform == Some(motor_protocol::Platform::Windows)
                && !self.config.windows_runners.is_empty()
        })
    }

    pub(super) fn windows_memory_wait_detail(
        &self,
        requested_mib: u64,
        reports: &[Result<Option<u64>, ()>],
    ) -> String {
        let reports = self
            .config
            .windows_runners
            .iter()
            .zip(reports)
            .map(|(runner, report)| {
                let name = &runner.name;
                match report {
                    Ok(Some(mib)) => format!("{name} {mib} MiB"),
                    Ok(None) => format!("{name} did not advertise memory"),
                    Err(()) => format!("{name} not answering"),
                }
            })
            .collect::<Vec<_>>()
            .join("; ");
        format!(
            "needs {requested_mib} MiB; no reachable Windows runner reports that much ({reports})"
        )
    }

    pub(super) async fn windows_memory_reports(&self, id: Uuid) -> Vec<Result<Option<u64>, ()>> {
        let mut probes = tokio::task::JoinSet::new();
        let mut reports = vec![Err(()); self.config.windows_runners.len()];
        for (index, runner) in self.config.windows_runners.iter().enumerate() {
            let connector = self.connector_for_target(runner.target());
            probes.spawn(async move {
                let report = open_for_request(connector.as_ref(), id, "windows_memory_discovery")
                    .await
                    .map(|channel| channel.job_vm_memory_mib)
                    .map_err(|_| ());
                (index, report)
            });
        }
        // Bound the entire pass, not one timeout per configured runner.
        let _ = tokio::time::timeout(WINDOWS_PROBE_TIMEOUT, async {
            while let Some(result) = probes.join_next().await {
                if let Ok((index, report)) = result {
                    reports[index] = report;
                }
            }
        })
        .await;
        reports
    }
    pub(super) async fn try_windows_queue_move(
        &self,
        id: Uuid,
        destination: Uuid,
        deadline: tokio::time::Instant,
        queue: &PlacementQueue,
        jobs_ahead: Option<u32>,
    ) -> Option<WindowsMove> {
        let runners = &self.config.windows_runners;
        let last_index = queue.last_windows_runner(runners.len())?;
        let (last, earlier) = runners[..=last_index].split_last()?;
        let bound = self.storage.job(id)?.windows_runner?;
        if &bound != last || self.pending(id) {
            return None;
        }
        let requested_mib = queue
            .windows_memory
            .as_ref()
            .map(|memory| memory.requested_mib);
        let probe_deadline = || deadline.min(tokio::time::Instant::now() + WINDOWS_PROBE_TIMEOUT);
        let connector = self.connector_for_target(last.target());
        // Decide from this job's own runner before touching any earlier runner.
        // If every queued job took an earlier runner's local slot to probe it,
        // new jobs could skip that runner while it sat idle and lengthen this queue.
        match jobs_ahead {
            Some(0) => {}
            Some(_) => return None,
            None => {
                // For runners that do not report queue order, only a sole
                // pending job is unambiguous.
                let sole = tokio::time::timeout_at(probe_deadline(), async {
                    let mut status_channel =
                        open_for_request(connector.as_ref(), destination, "windows_queue_move")
                            .await
                            .ok()?;
                    Some(
                        status_channel.queue_move
                            && probe_windows_status(&mut status_channel)
                                .await
                                .ok()?
                                .queue_depth
                                == 1,
                    )
                })
                .await;
                if !matches!(sole, Ok(Some(true))) {
                    return None;
                }
            }
        }
        let mut free = None;
        for (index, runner) in earlier.iter().enumerate() {
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            let Ok(permit) = self.windows_slots[index].clone().try_acquire_owned() else {
                continue;
            };
            let connector = self.connector_for_target(runner.target());
            let verified = tokio::time::timeout_at(probe_deadline(), async {
                let Ok(mut channel) =
                    open_for_request(connector.as_ref(), destination, "windows_queue_move").await
                else {
                    return false;
                };
                windows_memory_fits(channel.job_vm_memory_mib, requested_mib)
                    && probe_windows_status(&mut channel)
                        .await
                        .is_ok_and(|status| !windows_busy(&status, runner.max_concurrent))
            })
            .await;
            if matches!(verified, Ok(true)) {
                free = Some(WindowsMove { index, permit });
                break;
            }
        }
        let moved = free?;
        tokio::time::timeout_at(probe_deadline(), async {
            // A dedicated exchange cannot mistake a deadline withdrawal's
            // reply for permission to resubmit the command.
            let mut channel =
                open_for_request(connector.as_ref(), destination, "windows_queue_move")
                    .await
                    .ok()?;
            if !channel.queue_move || self.pending(id) || tokio::time::Instant::now() >= deadline {
                return None;
            }
            channel
                .send(Frame::Withdraw {
                    job_id: destination,
                    reason: Some(RefusalReason::Unknown(QUEUE_MOVE_REASON.into())),
                    spill: false,
                })
                .await
                .ok()?;
            matches!(
                channel.next_job().await,
                Ok(Incoming::Frame(Frame::WithdrawReply {
                    outcome: WithdrawOutcome::Withdrawn
                }))
            )
            .then_some(moved)
        })
        .await
        .ok()
        .flatten()
    }

    pub(super) fn windows_runner_named(&self, name: &str) -> Option<usize> {
        self.config
            .windows_runners
            .iter()
            .position(|runner| runner.name == name)
    }
    pub(super) fn windows_runner_index(&self, id: Uuid) -> Option<usize> {
        self.windows_runner_named(&self.storage.job(id)?.windows_runner?.name)
    }
    pub(super) fn rebind_windows_placement(
        &self,
        id: Uuid,
        queue: &PlacementQueue,
        index: usize,
    ) -> io::Result<bool> {
        // Runners retain refusals by destination ID. A proven before-start
        // retry needs a new ID, durably mapped before another Run can be sent.
        let rebind = || {
            self.storage.bind_windows_retry(
                id,
                self.config.windows_runners[index].clone(),
                queue.run_sent.then(Uuid::now_v7),
                u64::try_from(
                    queue
                        .deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .as_millis()
                        .div_ceil(1000),
                )
                .unwrap_or(u64::MAX),
            )
        };
        if let Some(windows) = &queue.windows {
            windows.retry(rebind)
        } else {
            rebind().map(|()| true)
        }
    }
}

pub(super) fn windows_memory_fits(reported_mib: Option<u64>, requested_mib: Option<u64>) -> bool {
    requested_mib.is_none_or(|requested| reported_mib.is_some_and(|reported| reported >= requested))
}

// A before-start refusal releases this destination, not the job's shared wait
// budget. Treat the last runner like every other runner so a later pass can
// use capacity that freed up elsewhere.
pub(super) fn windows_retryable_refusal(reason: &RefusalReason, detail: Option<&str>) -> bool {
    matches!(
        reason,
        RefusalReason::Unreachable | RefusalReason::RunnerDraining | RefusalReason::RunnerFull
    ) || (*reason == RefusalReason::WorkspaceSetupFailed && windows_slot_busy(detail))
}

fn windows_slot_busy(detail: Option<&str>) -> bool {
    detail.is_some_and(|detail| {
        detail == "windows_slot_busy"
            || detail.starts_with("windows_slot_busy:")
            || detail.ends_with(": windows_slot_busy")
            || detail.contains(": windows_slot_busy:")
    })
}

pub(super) fn windows_busy(status: &RunnerStatusReply, max_concurrent: usize) -> bool {
    status
        .health
        .as_ref()
        .is_some_and(|health| health.admission_blocked.is_some())
        || status
            .running_jobs
            .len()
            .saturating_add(status.queue_depth as usize)
            >= max_concurrent
        || status.health.as_ref().is_some_and(
            |h| matches!((h.permits_held, h.permits_cap), (Some(held), Some(cap)) if held >= cap),
        )
}

pub(super) async fn probe_windows_status(channel: &mut Channel) -> io::Result<RunnerStatusReply> {
    channel.send(Frame::Status).await?;
    match channel.next().await {
        Ok(Incoming::Frame(Frame::StatusReply(status))) => Ok(status),
        _ => Err(io::Error::other("Windows runner status unavailable")),
    }
}

pub(super) fn windows_memory_refusal<'a>(
    requested_mib: u64,
    reports: impl IntoIterator<Item = (&'a str, Option<u64>)>,
) -> String {
    let reports = reports
        .into_iter()
        .map(|(name, size)| {
            let size = size.map_or_else(|| "unknown".into(), |mib| format!("{mib} MiB"));
            format!("{name}: {size}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("no Windows runner fits the requested {requested_mib} MiB (reported job VM memory: {reports})")
}

#[cfg(test)]
mod tests {
    use super::bounded_windows_slot_detail;

    #[test]
    fn slot_wait_detail_truncates_at_a_runner_boundary() {
        let reports = (1..=8)
            .map(|index| format!("runner-{index} not answering"))
            .collect::<Vec<_>>()
            .join("; ");
        let detail = bounded_windows_slot_detail(&reports);
        assert_eq!(detail, "waiting for a Windows runner (runner-1 not answering; runner-2 not answering; runner-3 not answering; ...)");
        assert!(detail.len() < 120);
    }
}
