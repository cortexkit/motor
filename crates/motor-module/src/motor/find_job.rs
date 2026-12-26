//! Completes a shortened job ID, so that `ck motor attach` and `ck motor cancel`
//! take the IDs that `ck motor list` shows. It says nothing else about the job.

use super::{
    first::{ambiguous, job_prefix, not_a_job_id, not_found, Refusal},
    Motor,
};
use motor_protocol::Uuid;
use serde::{Deserialize, Serialize};

/// The operation name. Like the other operator-only operations it is served
/// on direct local routes only and is not listed in the module manifest.
pub(crate) const OPERATION: &str = "hosted.find_job";

pub(crate) use super::first::Request;

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) job_id: Uuid,
}

impl Motor {
    /// The one job of this computer whose ID starts with `wanted`, ended ones
    /// included, because their output can still be read.
    pub(crate) fn find_job(&self, wanted: &str) -> Result<Reply, Refusal> {
        let prefix = job_prefix(wanted).ok_or_else(not_a_job_id)?;
        let jobs = self.storage.jobs_starting_with(&prefix);
        match jobs.as_slice() {
            [] => Err(not_found(&prefix)),
            [(job_id, _)] => Ok(Reply { job_id: *job_id }),
            _ => Err(ambiguous(&prefix, "builds", jobs.iter().map(|(id, _)| *id))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motor::first::tests::{Rig, ID, PREFIX, TWIN};
    use motor_protocol::{Outcome, TerminalRecord};

    #[tokio::test]
    async fn a_shortened_id_finds_one_job_and_several_are_listed() {
        let rig = Rig::new().await;
        assert_eq!(
            rig.motor.find_job(PREFIX).unwrap_err().message,
            format!("no build here has a job ID that starts with {PREFIX}")
        );
        let id = rig.waiting(ID);
        let ended = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0);
        rig.motor.storage.local_terminal(ended).unwrap();
        assert_eq!(rig.motor.find_job(PREFIX), Ok(Reply { job_id: id }));
        // One job has ended and the other waits: only the caller knows which it meant.
        rig.waiting(TWIN);
        assert_eq!(
            rig.motor.find_job(PREFIX).unwrap_err().message,
            format!("{PREFIX} fits several builds: {ID}, {TWIN}; give more of the job ID")
        );
        assert_eq!(rig.motor.find_job(ID), Ok(Reply { job_id: id }));
        assert_eq!(
            rig.motor.find_job("01a29e4b").unwrap_err().code,
            "invalid_params"
        );
    }
}
