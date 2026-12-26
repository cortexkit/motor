//! `ck motor list`: the builds of this computer that wait, upload or run, as
//! ck-motor's own records show them. Nothing here asks a server or the broker.
//!
//! The owner's rule for this list: it says nothing about CortexKit's servers or
//! about other customers. A wait text from the broker can carry such figures,
//! so a reason is never copied from one. [`reason`] picks one of a few fixed
//! sentences instead.

use super::{health::platform_name, restart, wait_cause::WaitCause, Motor};
use crate::storage::Job;
use motor_protocol::{Platform, ProgressPhase, Uuid};
use serde::{Deserialize, Serialize};

/// The operation name. Like the other operator-only operations it is served
/// on direct local routes only and is not listed in the module manifest.
pub(crate) const OPERATION: &str = "hosted.list";

/// What `ck motor list` calls itself when it opens its route. While
/// `admit_direct_exec` is off, a local program gets no route at all, except one
/// opened under this name, which then serves only [`OPERATION`]. Any program
/// may use the name, so it must never allow more than that.
pub(crate) const HARNESS: &str = "ck-motor-list";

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
    /// `None` while its clock stands still, because an earlier build holds its
    /// checkout.
    pub(crate) gives_up_at_ms: Option<u64>,
    /// Only for a waiting build: its place among this computer's waiting builds
    /// for the same platform, where 1 is next. Builds of other computers and
    /// people aren't counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) place: Option<u64>,
}

/// The waiting builds of one platform in the broker's order: by age, except that
/// a build put first and its project's oldest waiting build change places. Takes
/// each build with its project, if known, and whether it was put first.
fn line<P: PartialEq>(mut waiting: Vec<(u64, Uuid, Option<P>, bool)>) -> Vec<Uuid> {
    waiting.sort_by_key(|(asked_at_ms, id, ..)| (*asked_at_ms, *id));
    let first: Vec<_> = waiting
        .iter()
        .filter(|(_, _, project, first)| *first && project.is_some())
        .map(|(_, id, ..)| *id)
        .collect();
    for id in first {
        let at = waiting.iter().position(|(_, other, ..)| *other == id);
        let at = at.expect("the build is in the line");
        let oldest = waiting
            .iter()
            .position(|(_, _, project, _)| *project == waiting[at].2);
        waiting.swap(at, oldest.expect("the build itself has this project"));
    }
    waiting.into_iter().map(|(_, id, ..)| id).collect()
}

/// Why a build waits, in words that say nothing about servers or other builds'
/// numbers.
fn reason(platform: &str, cause: Option<WaitCause>) -> String {
    use crate::hosted::{
        CUT_UPLOAD_LABEL, PROJECT_FIRST_LABEL, RECONNECTING_LABEL, WORKSPACE_BUSY_LABEL,
    };
    let target = match cause {
        Some(WaitCause::ProjectFirst) => return PROJECT_FIRST_LABEL.into(),
        Some(WaitCause::Reconnecting) => return RECONNECTING_LABEL.into(),
        Some(WaitCause::Unreachable) => {
            return "CortexKit can't be reached; trying again".into();
        }
        Some(WaitCause::ServerUnreachable) => {
            return "the build server can't be reached; trying again".into();
        }
        Some(WaitCause::VaultLocked) => {
            return "waiting for the vault, which is locked; run `ck auth unlock`".into();
        }
        Some(WaitCause::CutUpload) => return CUT_UPLOAD_LABEL.into(),
        Some(WaitCause::Restart) => return restart::NOTICE.into(),
        Some(WaitCause::SiblingCheckout) => "an earlier job on a sibling checkout",
        Some(WaitCause::Checkout | WaitCause::CheckoutDisk) => WORKSPACE_BUSY_LABEL,
        Some(WaitCause::Capacity | WaitCause::Memory | WaitCause::Other) | None => match platform {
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
        let jobs = self.storage.health_jobs();
        let mut builds: Vec<_> = jobs
            .iter()
            .filter(|(_, job)| !job.retired_direct_windows())
            .map(|(id, job)| (self.build(*id, job), job))
            .filter(|(build, _)| {
                request
                    .platform
                    .as_ref()
                    .is_none_or(|wanted| *wanted == build.platform)
            })
            .collect();
        for platform in ["linux", "windows", "macos"] {
            let waiting = builds
                .iter()
                .filter(|(build, _)| build.state == State::Waiting && build.platform == platform)
                .map(|(build, job)| {
                    let project = job.queue_project();
                    (build.asked_at_ms, build.job_id, project, build.first)
                })
                .collect();
            for (place, id) in (1..).zip(line(waiting)) {
                if let Some((build, _)) = builds.iter_mut().find(|(build, _)| build.job_id == id) {
                    build.place = Some(place);
                }
            }
        }
        let mut builds: Vec<_> = builds.into_iter().map(|(build, _)| build).collect();
        builds.sort_by_key(|build| {
            let waiting = build.state == State::Waiting;
            // A build that is still being copied isn't in the line, so it comes
            // after those that wait.
            let group = match build.state {
                State::Waiting => 1,
                State::Copying => 2,
                State::Uploading | State::Preparing | State::Running | State::Returning => 0,
            };
            (
                group,
                ["linux", "windows", "macos"]
                    .iter()
                    .position(|name| waiting && *name == build.platform),
                build.place,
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
        let (state, cause) = if returning_since.is_some() {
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
            reason: (state == State::Waiting).then(|| reason(platform, cause)),
            gives_up_at_ms: (state == State::Waiting)
                .then(|| self.gives_up_at_ms(id, job, cause))
                .flatten(),
            // Only the whole list shows the place.
            place: None,
        }
    }

    fn gives_up_at_ms(&self, id: Uuid, job: &Job, cause: Option<WaitCause>) -> Option<u64> {
        let route = job.hosted_route_ref();
        let Some(budget) = route.and_then(|route| route.queue_budget) else {
            // An older ck-motor didn't save when the clock ran.
            return Some(
                asked_at_ms(id).saturating_add(job.queue_wait_limit_s.saturating_mul(1000)),
            );
        };
        if !route.is_some_and(|route| route.run_sent()) || job.interrupted_upload() {
            return budget.gives_up_at_ms(job.queue_wait_limit_s);
        }
        // The server counts now, and stops its clock for the checkout as well.
        if cause.is_some_and(|cause| cause.is_checkout()) {
            return None;
        }
        let waited_ms = self.last_hosted_reply(id)?.queue_wait_ms?;
        let left_ms = job.server_queue_wait_s().saturating_mul(1000);
        Some(crate::storage::now_ms().saturating_add(left_ms.saturating_sub(waited_ms)))
    }

    /// The state of a job whose command hasn't started and, while it waits,
    /// what for, as its caller is told.
    fn state_before_start(
        &self,
        id: Uuid,
        job: &Job,
        reporter: Option<&super::progress::Reporter>,
    ) -> (State, Option<WaitCause>) {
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
            // a cut upload only some waits say more than the notice.
            let notice = self.wait_notice(id, job).map(WaitCause::from_text);
            let cause = reporter
                .and_then(|reporter| reporter.hosted_lease_wait())
                .map(|wait| wait.cause)
                .filter(|cause| notice.is_none() || cause.outweighs_notice())
                .or(notice);
            return (State::Waiting, cause);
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
            ("queued", waiting) => (State::Waiting, waiting.map(WaitCause::from_text)),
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
