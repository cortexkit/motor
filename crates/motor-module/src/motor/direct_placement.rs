use super::Motor;
use motor_protocol::Uuid;

impl Motor {
    pub(crate) fn direct_awaiting_placement(&self, id: Uuid) -> bool {
        self.storage
            .job(id)
            .is_some_and(|job| job.direct_awaiting_placement())
    }

    /// The runner a direct job was sent to. None while the job is still
    /// choosing a runner: it is bound to a candidate from submission onward,
    /// and naming that candidate would claim a runner that never received it.
    pub(crate) fn direct_placement(&self, id: Uuid) -> Option<String> {
        let job = self
            .storage
            .job(id)
            .filter(|job| !job.direct_awaiting_placement())?;
        job.windows_runner
            .map(|runner| {
                if runner.name.is_empty() {
                    runner.instance
                } else {
                    runner.name
                }
            })
            .or(job.runner_instance)
    }
}

#[cfg(test)]
mod tests {
    use crate::{Config, Motor};
    use cortexkit_test_support::ScratchDir;
    use motor_protocol::Uuid;

    #[tokio::test]
    async fn windows_status_placement_waits_for_a_committed_run() {
        let scratch = ScratchDir::new("motor-windows-placement-unsent");
        let motor = Motor::open(Config::default(), &scratch).unwrap();
        let id = Uuid::now_v7();
        motor
            .storage
            .create_authorized(id, 60, None, (None, true), false, None)
            .unwrap();
        motor
            .storage
            .bind_windows(
                id,
                crate::WindowsRunner {
                    name: "windows-builder".into(),
                    instance: "private-service-instance".into(),
                    host: "192.0.2.10".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        // Bound as a candidate only: the runner has not received the job.
        assert!(motor.direct_awaiting_placement(id));
        assert_eq!(motor.direct_placement(id), None);
        // Once a Run is committed, status names the runner as before.
        motor.storage.run_sent(id, false).unwrap();
        assert!(!motor.direct_awaiting_placement(id));
        assert_eq!(
            motor.direct_placement(id).as_deref(),
            Some("windows-builder")
        );
    }
}
