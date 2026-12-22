use super::*;

fn report(overdue: Option<bool>) -> motor_protocol::TenantEvent {
    serde_json::from_value(json!({
        "event_seq": 1, "event": "setup_phase", "jti": JOB,
        "setup": {"phase": "copying files", "finished": false, "elapsed_ms": 960_000,
            "overdue": overdue},
    }))
    .unwrap()
}

fn delivered(runtime: &Arc<Runtime>) {
    let id = claim(runtime, &claims(JOB));
    let mut host = runtime.host.lock().unwrap();
    host.begin_job_boot(JOB).unwrap().unwrap();
    host.job_runner_hello(JOB).unwrap();
    host.delivered(id).unwrap();
}

fn stops(fake: &Fake) -> usize {
    let stop = format!("stop:{JOB}");
    let calls = fake.calls.lock().unwrap();
    calls.iter().filter(|call| **call == stop).count()
}

/// The guest never powers off while its preparation runs, so the host ends the
/// VM. It first leaves the terminal time to arrive.
#[test]
fn an_overdue_setup_stops_the_job_vm_after_its_terminal_or_a_short_wait() {
    for settled in [false, true] {
        let (runtime, fake, _) = fixture();
        delivered(&runtime);
        let now = unix_ms();
        runtime.observe_overdue_setup(JOB, &report(None), now);
        runtime.stop_overdue_setups(now + 60_000).unwrap();
        assert_eq!(
            stops(&fake),
            0,
            "a report about one operation stops nothing"
        );

        runtime.observe_overdue_setup(JOB, &report(Some(true)), now);
        if settled {
            let mut host = runtime.host.lock().unwrap();
            let execution = host.snapshot.per_job.executions.get_mut(JOB).unwrap();
            execution
                .evidence
                .get_or_insert_with(Default::default)
                .winner = Some(crate::state::settlement::Winner::Guest);
        } else {
            runtime.stop_overdue_setups(now + 14_999).unwrap();
            assert_eq!(stops(&fake), 0);
        }
        let due = if settled { now } else { now + 15_000 };
        runtime.stop_overdue_setups(due).unwrap();
        runtime.stop_overdue_setups(due + 1).unwrap();
        assert_eq!(stops(&fake), 1);
    }
}

#[test]
fn a_setup_that_returned_leaves_the_job_vm_alone() {
    let (runtime, fake, _) = fixture();
    delivered(&runtime);
    let now = unix_ms();
    runtime.observe_overdue_setup(JOB, &report(Some(true)), now);
    runtime.observe_overdue_setup(JOB, &report(Some(false)), now + 1);
    runtime.stop_overdue_setups(now + 60_000).unwrap();
    assert_eq!(stops(&fake), 0);
}
