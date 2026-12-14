use super::Motor;
use motor_protocol::Uuid;

impl Motor {
    /// The Linux runner a legacy direct job was sent to.
    pub(crate) fn direct_placement(&self, id: Uuid) -> Option<String> {
        self.storage.job(id)?.runner_instance
    }

    pub(super) fn check_followup_route(job: Option<&crate::storage::Job>) -> std::io::Result<()> {
        if job.is_some_and(crate::storage::Job::retired_direct_windows) {
            return Err(std::io::Error::other(
                "the job ran on the retired direct Windows route",
            ));
        }
        Ok(())
    }
}
