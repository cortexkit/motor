//! Starting an `exec-remote/v1` job whose caller asked for returned files.
use super::{submission_key::KeyRecord, JobStream, Motor};
use crate::storage::JobAttribution;
use motor_protocol::RunRequest;
use std::io;

/// Who submits a job, and what its records need from that.
pub(super) struct Submitter {
    pub name: String,
    pub key: Option<KeyRecord>,
    pub agent_returns: Option<AgentReturns>,
}
impl Submitter {
    pub(super) fn direct() -> Self {
        Self {
            name: "direct".into(),
            key: None,
            agent_returns: None,
        }
    }
}

/// What turns the paths of returned files back into the ones an agent sent.
pub(super) struct AgentReturns {
    pub cwd: String,
    pub requested: Option<Vec<String>>,
}

impl Motor {
    /// Start an agent job with attribution and optional returned files. With
    /// returns, `cwd` is the request's working directory: it is stored with
    /// the job so the agent route can forward the runner's return result with
    /// cwd-relative paths, including after a restart or a reattach.
    #[cfg(test)]
    pub(crate) fn run_agent(
        &self,
        request: RunRequest,
        attribution: Option<JobAttribution>,
        returns: Option<crate::agent_route::ReturnRequest>,
    ) -> io::Result<JobStream> {
        self.run_agent_recorded(request, attribution, returns, None, "reserved:aft")
    }
    pub(crate) fn run_agent_recorded(
        &self,
        request: RunRequest,
        attribution: Option<JobAttribution>,
        returns: Option<crate::agent_route::ReturnRequest>,
        key: Option<KeyRecord>,
        caller: &str,
    ) -> io::Result<JobStream> {
        let (options, agent_returns) = match returns {
            Some(crate::agent_route::ReturnRequest {
                options,
                cwd,
                requested,
            }) => (options, Some(AgentReturns { cwd, requested })),
            None => Default::default(),
        };
        self.run_classified_keyed(
            request,
            (attribution, None),
            super::GatePolicy::Ordinary,
            false,
            false,
            None,
            options,
            Submitter {
                name: caller.into(),
                key,
                agent_returns,
            },
        )
    }
}
