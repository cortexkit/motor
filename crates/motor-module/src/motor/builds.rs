//! `ck motor list`: the builds of this computer that wait, upload or run, as
//! ck-motor's own records show them. Nothing here asks a server or the broker.
//!
//! The owner's rule for this list: it says nothing about CortexKit's servers or
//! about other customers. A wait text from the broker can carry such figures,
//! so a reason is never copied from one. [`reason`] picks one of a few fixed
//! sentences instead.

use super::{health::platform_name, restart, Motor};
use crate::storage::Job;
use motor_protocol::{Platform, ProgressPhase, Uuid};
use serde::{Deserialize, Serialize};

/// The operation name. Like the other operator-only operations it is served
/// on direct local routes only and is not listed in the module manifest.
pub(crate) const OPERATION: &str = "hosted.list";

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Request {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) platform: Option<String>,
}

/// Also the object that `ck motor list --json` prints, so its members are part
/// of the documented command.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) builds: Vec<Build>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Waiting,
    /// It has a server, and its files are being sent there.
    Uploading,
    /// Its files are being copied on this computer. It hasn't asked for a server
    /// yet, so it isn't in the line.
    Copying,
    /// Its checkout is being set up on the server.
    Preparing,
    Running,
    /// Its command has ended, and the files it returns are on their way.
    Returning,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Build {
    pub(crate) job_id: Uuid,
    pub(crate) state: State,
    pub(crate) platform: String,
    pub(crate) project: Option<String>,
    pub(crate) folder: Option<String>,
    pub(crate) asked_at_ms: u64,
    /// When the state began. A waiting build waits since it was asked for.
    pub(crate) since_ms: u64,
    pub(crate) time_limit_s: Option<u64>,
    pub(crate) first: bool,
    /// Only for a waiting build.
    pub(crate) reason: Option<String>,
    /// When a waiting build ends without having run if no server is free until then.
    pub(crate) gives_up_at_ms: Option<u64>,
}

/// Why a build waits, in words that say nothing about servers or other builds'
/// numbers. `label` is the wait text its own caller sees.
fn reason(platform: &str, label: Option<&str>) -> String {
    use crate::hosted::{
        CUT_UPLOAD_LABEL, PROJECT_FIRST_LABEL, RECONNECTING_LABEL, WORKSPACE_BUSY_LABEL,
    };
    let label = label.unwrap_or_default();
    if let Some(known) = [
        PROJECT_FIRST_LABEL,
        RECONNECTING_LABEL,
        CUT_UPLOAD_LABEL,
        restart::NOTICE,
    ]
    .into_iter()
    .find(|known| label.starts_with(known))
    {
        return known.into();
    }
    let target = match label {
        "sibling user of this checkout" | "sibling checkout owner" => {
            "an earlier job on a sibling checkout"
        }
        "workspace owner" | "checkout disk" => WORKSPACE_BUSY_LABEL,
        _ if label.starts_with(WORKSPACE_BUSY_LABEL) => WORKSPACE_BUSY_LABEL,
        _ => match platform {
            "macos" => crate::hosted::MACOS_LEASE_WAIT_LABEL,
            "windows" => crate::hosted::WINDOWS_LEASE_WAIT_LABEL,
            _ => crate::hosted::LEASE_WAIT_LABEL,
        },
    };
    format!("waiting for {target}")
}

pub(super) fn asked_at_ms(id: Uuid) -> u64 {
    // ck-motor makes the job ID, a UUIDv7, when the job is submitted.
    id.get_timestamp().map_or(0, |timestamp| {
        let (seconds, nanos) = timestamp.to_unix();
        seconds * 1000 + u64::from(nanos) / 1_000_000
    })
}

fn time_limit_s(job: &Job) -> Option<u64> {
    job.hosted_route_ref()
        .and_then(|route| Some(route.lease_request.as_ref()?.timeout_s))
        .or_else(|| job.resume.as_ref()?["request"]["timeout"].as_u64())
}

/// The caller's folder as its job names it.
pub(super) fn folder(job: &Job) -> Option<String> {
    job.workspace_key
        .clone()
        .filter(|folder| !folder.is_empty())
}

pub(super) fn platform(job: &Job) -> &'static str {
    platform_name(&job.platform().unwrap_or(Platform::Linux))
}

impl Motor {
    pub(crate) fn builds(&self, request: &Request) -> Reply {
        let mut builds: Vec<_> = self
            .storage
            .health_jobs()
            .into_iter()
            .filter(|(_, job)| !job.retired_direct_windows())
            .map(|(id, job)| self.build(id, &job))
            .filter(|build| {
                request
                    .platform
                    .as_ref()
                    .is_none_or(|wanted| *wanted == build.platform)
            })
            .collect();
        builds.sort_by_key(|build| {
            let waiting = build.state == State::Waiting;
            // A build that is still being copied isn't in the line, so it comes
            // after those that wait.
            let place = match build.state {
                State::Waiting => 1,
                State::Copying => 2,
                State::Uploading | State::Preparing | State::Running | State::Returning => 0,
            };
            (
                place,
                ["linux", "windows", "macos"]
                    .iter()
                    .position(|name| waiting && *name == build.platform),
                build.asked_at_ms,
                build.job_id,
            )
        });
        Reply { builds }
    }

    pub(super) fn build(&self, id: Uuid, job: &Job) -> Build {
        let platform = platform(job);
        let (project, started_at_ms) = self.storage.project_and_start(id);
        let started_at_ms = job
            .hosted_route_ref()
            .and_then(|route| route.started_at_ms)
            .or(started_at_ms);
        let reporter = self
            .health_progress
            .lock()
            .unwrap()
            .get(&id)
            .map(|(_, reporter)| reporter.clone());
        let returning_since = reporter
            .as_ref()
            .and_then(|reporter| reporter.returning_since());
        let (state, label) = if returning_since.is_some() {
            (State::Returning, None)
        } else if started_at_ms.is_some() {
            (State::Running, None)
        } else {
            self.state_before_start(id, job, reporter.as_ref())
        };
        let asked_at_ms = asked_at_ms(id);
        let since_ms = match state {
            State::Waiting => asked_at_ms,
            State::Running => started_at_ms.unwrap_or(asked_at_ms),
            State::Returning => returning_since.unwrap_or(asked_at_ms),
            State::Copying | State::Uploading | State::Preparing => reporter
                .and_then(|reporter| reporter.step_age())
                .map(|age| {
                    crate::storage::now_ms()
                        .saturating_sub(u64::try_from(age.as_millis()).unwrap_or(u64::MAX))
                })
                // Between two steps, the time it got its server is the best
                // answer: a long wait must not count as a long upload.
                .or_else(|| {
                    let waited = job.hosted_route_ref()?.placement_wait_ms?;
                    Some(asked_at_ms.saturating_add(waited))
                })
                .unwrap_or(asked_at_ms),
        };
        Build {
            job_id: id,
            state,
            platform: platform.into(),
            project,
            folder: folder(job),
            asked_at_ms,
            since_ms,
            time_limit_s: time_limit_s(job),
            first: job.went_first,
            reason: (state == State::Waiting).then(|| reason(platform, label.as_deref())),
            gives_up_at_ms: (state == State::Waiting)
                .then(|| asked_at_ms.saturating_add(job.queue_wait_limit_s.saturating_mul(1000))),
        }
    }

    /// The state of a job whose command hasn't started and, while it waits,
    /// the wait text its caller sees.
    fn state_before_start(
        &self,
        id: Uuid,
        job: &Job,
        reporter: Option<&super::progress::Reporter>,
    ) -> (State, Option<String>) {
        let phase = reporter.and_then(|reporter| reporter.current_phase());
        let sent = job
            .hosted_route_ref()
            .is_none_or(|route| route.run_sent() && !job.interrupted_upload());
        if !sent {
            if job
                .hosted_route_ref()
                .is_some_and(|route| route.placement.is_some() && !job.interrupted_upload())
            {
                return (State::Uploading, None);
            }
            let copied = job
                .resume
                .as_ref()
                .is_some_and(|resume| !resume["capture"].is_null())
                || job
                    .hosted_route_ref()
                    .is_some_and(|route| route.lease_attempted);
            if !copied && reporter.is_some() {
                return (State::Copying, None);
            }
            // The same choice as in the caller's own status: after a restart or
            // a cut upload only these two waits say more than the notice.
            let notice = self.wait_notice(id, job).map(str::to_owned);
            let label = reporter
                .and_then(|reporter| reporter.hosted_lease_wait())
                .filter(|label| {
                    notice.is_none()
                        || label.starts_with(crate::hosted::WORKSPACE_BUSY_LABEL)
                        || label.starts_with(crate::hosted::PROJECT_FIRST_LABEL)
                })
                .or(notice);
            return (State::Waiting, label);
        }
        if reporter.is_some_and(|reporter| reporter.is_preparing()) {
            return (State::Preparing, None);
        }
        if phase == Some(ProgressPhase::Upload) {
            return (State::Uploading, None);
        }
        let Some(reply) = self.last_hosted_reply(id) else {
            return (State::Uploading, None);
        };
        match (reply.state.as_str(), reply.waiting_on.as_deref()) {
            ("running", _) => (State::Running, None),
            ("starting", _) | ("queued", Some("workspace setup")) => (State::Preparing, None),
            ("queued", _) => (State::Waiting, reply.waiting_on),
            // The upload of a caller that asked for progress is a phase of its
            // own. Once that ended, the server sets up the checkout.
            ("uploading", _) if reporter.is_some_and(|r| r.enabled()) && phase.is_none() => {
                (State::Preparing, None)
            }
            _ => (State::Uploading, None),
        }
    }
}

#[cfg(test)]
mod tests;
