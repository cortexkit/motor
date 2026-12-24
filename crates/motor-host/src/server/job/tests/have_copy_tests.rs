//! A new workspace gets its copy of a warm disk before the host answers what
//! that workspace holds, so the caller's first upload carries only what is new.
use super::fork_tests::{donor, setup, ROOT};
use super::*;

const SIBLING: &str = "/home/sibling";
const DEPENDENCY: &str = "https://example.com/dependency.git";

/// A donor whose disk also holds a sibling repository and a Git dependency.
fn full_donor(runtime: &Runtime, id: &str) {
    let mut host = runtime.host.lock().unwrap();
    donor(&mut host, id, 1);
    let mirror = |repository: Option<&str>, dependency: Option<&str>, commit: &str| {
        motor_protocol::MirrorRef {
            repository: repository.map(str::to_owned),
            dependency: dependency.map(str::to_owned),
            reference: format!("refs/test/{commit}"),
            commit: commit.into(),
        }
    };
    let disk = host.snapshot.per_job.disks.get_mut(id).unwrap();
    disk.have.extend([
        mirror(Some(SIBLING), None, "sibling-commit"),
        mirror(None, Some(DEPENDENCY), "dependency-commit"),
    ]);
    // The synthetic donor job is settled and has no replay store to reopen.
    host.snapshot
        .per_job
        .executions
        .get_mut(&format!("history-{id}"))
        .unwrap()
        .replay_completion = Some(ReplayCompletion::Quarantined);
}

fn open_gate(fake: &Fake) {
    *fake.gate.0.lock().unwrap() = true;
    fake.gate.1.notify_all();
}

fn copies(fake: &Fake) -> usize {
    fake.forks.lock().unwrap().len()
}

fn disk_id(runtime: &Runtime, job: &str) -> String {
    runtime.host.lock().unwrap().snapshot.per_job.executions[job]
        .disk_id
        .clone()
}

fn copied_from(runtime: &Runtime, job: &str) -> Option<String> {
    let disk = disk_id(runtime, job);
    runtime.host.lock().unwrap().snapshot.per_job.disks[&disk]
        .forked_from
        .clone()
}

async fn greet(client: &mut tokio::io::DuplexStream) {
    next_type(client, "lease_ok").await;
    write_frame(client, &hello()).await.unwrap();
    next_type(client, "hello").await;
}

async fn send_have(client: &mut tokio::io::DuplexStream) {
    let have = json!({
        "type":"have",
        "repositories":[
            {"repository":ROOT,"commits":["offered"]},
            {"repository":SIBLING,"commits":["offered"]},
        ],
        "git_dependencies":[DEPENDENCY],
    });
    write_frame(client, &have).await.unwrap();
}

async fn send_run(client: &mut tokio::io::DuplexStream, job: &str, root: &str) {
    let mut request = run(job);
    request["repository_root"] = json!(root);
    request["queue_wait_limit_s"] = json!(0);
    write_frame(client, &request).await.unwrap();
    next_type(client, "accepted").await;
}

fn assert_held(reply: &Value, id: &str) {
    assert_eq!(
        reply["repositories"],
        json!([
            {"repository":ROOT,"commits":[format!("commit-{id}")]},
            {"repository":SIBLING,"commits":["sibling-commit"]},
        ])
    );
    assert_eq!(
        reply["git_dependencies"],
        json!([{"url":DEPENDENCY,"commits":["dependency-commit"]}])
    );
}

fn assert_nothing_held(reply: &Value) {
    assert_eq!(
        reply["repositories"],
        json!([
            {"repository":ROOT,"commits":[]},
            {"repository":SIBLING,"commits":[]},
        ])
    );
    assert_eq!(
        reply["git_dependencies"],
        json!([{"url":DEPENDENCY,"commits":[]}])
    );
}

async fn end(
    runtime: &Arc<Runtime>,
    job: &str,
    client: tokio::io::DuplexStream,
    task: tokio::task::JoinHandle<Result<()>>,
) {
    drop(client);
    task.await.unwrap().unwrap();
    runtime.stop_job(job, true, false).unwrap();
}

#[tokio::test]
async fn first_have_of_a_new_workspace_lists_what_its_copied_disk_holds() {
    let (runtime, fake, _storage, c, id) = setup();
    full_donor(&runtime, "donor");
    let (mut client, task) = start(runtime.clone(), c, id).await;
    greet(&mut client).await;
    send_have(&mut client).await;
    assert_held(&next_type(&mut client, "have_reply").await, "donor");
    assert_eq!(copies(&fake), 1);
    assert_eq!(fake.forks.lock().unwrap()[0].repository_root, ROOT);
    assert!(fake.job_starts.lock().unwrap().is_empty());

    // The copy changed the record, so asking again gives the same answer.
    send_have(&mut client).await;
    assert_held(&next_type(&mut client, "have_reply").await, "donor");
    send_run(&mut client, JOB, ROOT).await;
    next_type(&mut client, "output").await;
    assert_eq!(copies(&fake), 1, "boot must not replace the promised disk");
    assert_eq!(fake.guest_identity.lock().unwrap()[0]["forked"], true);
    end(&runtime, JOB, client, task).await;
}

#[tokio::test]
async fn run_for_another_repository_keeps_the_copy() {
    let (runtime, fake, _storage, c, id) = setup();
    full_donor(&runtime, "donor");
    let (mut client, task) = start(runtime.clone(), c, id).await;
    greet(&mut client).await;
    send_have(&mut client).await;
    assert_held(&next_type(&mut client, "have_reply").await, "donor");
    send_run(&mut client, JOB, "/home/other").await;
    next_type(&mut client, "output").await;
    assert_eq!(copies(&fake), 1);
    let disk = disk_id(&runtime, JOB);
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.per_job.disks[&disk].repository_key,
        Some(crate::state::jobs::forks::repository_key("/home/other"))
    );
    end(&runtime, JOB, client, task).await;
}

#[tokio::test]
async fn a_copy_that_failed_at_have_is_tried_again_at_boot() {
    let (runtime, fake, _storage, c, id) = setup();
    full_donor(&runtime, "donor");
    *fake.fork_error.lock().unwrap() = Some("clone failed".into());
    let (mut client, task) = start(runtime.clone(), c, id).await;
    greet(&mut client).await;
    send_have(&mut client).await;
    assert_nothing_held(&next_type(&mut client, "have_reply").await);
    assert_eq!(copies(&fake), 1);
    assert_eq!(copied_from(&runtime, JOB), None);
    *fake.fork_error.lock().unwrap() = None;
    // Only a connection's first question copies; a later one just reads.
    send_have(&mut client).await;
    assert_nothing_held(&next_type(&mut client, "have_reply").await);
    assert_eq!(copies(&fake), 1);
    send_run(&mut client, JOB, ROOT).await;
    next_type(&mut client, "output").await;
    assert_eq!(copies(&fake), 2);
    assert_eq!(copied_from(&runtime, JOB).as_deref(), Some("donor"));
    end(&runtime, JOB, client, task).await;
}

#[tokio::test(start_paused = true)]
async fn a_slow_copy_gets_an_empty_answer_and_boot_waits_for_it() {
    let (runtime, fake, _storage, c, id) = setup();
    full_donor(&runtime, "donor");
    hold_boot(&fake, "fork");
    let (mut client, task) = start(runtime.clone(), c, id).await;
    greet(&mut client).await;
    let asked = tokio::time::Instant::now();
    send_have(&mut client).await;
    fake.entered.notified().await;
    tokio::time::advance(HAVE_COPY_WAIT).await;
    assert_nothing_held(&next_type(&mut client, "have_reply").await);
    assert!(asked.elapsed() >= HAVE_COPY_WAIT);

    send_run(&mut client, JOB, ROOT).await;
    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(1)).await;
        next_type(&mut client, "heartbeat").await;
    }
    {
        let host = runtime.host.lock().unwrap();
        assert!(!host.job_boot_disk_ready(JOB));
        assert!(!host.snapshot.per_job.executions[JOB].boot_started);
    }
    tokio::time::resume();
    open_gate(&fake);
    next_type(&mut client, "output").await;
    assert_eq!(copies(&fake), 1);
    assert_eq!(copied_from(&runtime, JOB).as_deref(), Some("donor"));
    assert_eq!(fake.guest_identity.lock().unwrap()[0]["forked"], true);
    end(&runtime, JOB, client, task).await;
}

/// Ends JOB while its copy runs; returns once the copy has settled the job.
async fn end_during_copy(control: &str) -> (Arc<Runtime>, Arc<Fake>, Arc<Storage>, Claims, String) {
    let (runtime, fake, storage, c, id) = setup();
    full_donor(&runtime, "donor");
    hold_boot(&fake, "fork");
    let (mut client, task) = start(runtime.clone(), c.clone(), id).await;
    greet(&mut client).await;
    send_have(&mut client).await;
    fake.entered.notified().await;
    next_type(&mut client, "heartbeat").await;
    if control == "withdraw" {
        // Withdrawal needs a Run, whose caller no longer waits for the reply.
        let mut request = run(JOB);
        request["repository_root"] = json!(ROOT);
        request["queue_wait_limit_s"] = json!(0);
        write_frame(&mut client, &request).await.unwrap();
        assert_nothing_held(&next_type(&mut client, "have_reply").await);
        next_type(&mut client, "accepted").await;
    }
    write_frame(&mut client, &json!({"type":control,"job_id":JOB}))
        .await
        .unwrap();
    next_type(&mut client, &format!("{control}_reply")).await;
    assert_eq!(next_type(&mut client, "terminal").await["ran"], "none");
    drop(client);
    task.await.unwrap().unwrap();
    // The running copy still owns the job's place on the disk.
    let disk = disk_id(&runtime, JOB);
    {
        let host = runtime.host.lock().unwrap();
        assert!(!host.snapshot.per_job.executions[JOB].ended, "{control}");
        assert_eq!(host.snapshot.per_job.disks[&disk].queue, [JOB]);
    }
    assert!(storage.held.lock().unwrap().contains(JOB));
    open_gate(&fake);
    storage.released.notified().await;
    {
        let host = runtime.host.lock().unwrap();
        assert!(host.snapshot.per_job.executions[JOB].ended, "{control}");
        assert!(host.snapshot.per_job.disks[&disk].queue.is_empty());
        assert!(!host.snapshot.per_job.disks[&disk].quarantined);
    }
    assert!(fake.job_starts.lock().unwrap().is_empty());
    assert_eq!(copies(&fake), 1);
    (runtime, fake, storage, c, disk)
}

#[tokio::test]
async fn cancel_and_withdraw_during_the_copy_leave_it_for_the_next_job() {
    for control in ["cancel", "withdraw"] {
        let (runtime, fake, _storage, mut c, disk) = end_during_copy(control).await;
        c.jti = JOB2.into();
        let id = claim(&runtime, &c);
        assert_eq!(disk_id(&runtime, JOB2), disk);
        let (mut client, task) = start(runtime.clone(), c, id).await;
        greet(&mut client).await;
        send_have(&mut client).await;
        assert_held(&next_type(&mut client, "have_reply").await, "donor");
        send_run(&mut client, JOB2, ROOT).await;
        next_type(&mut client, "output").await;
        assert_eq!(copies(&fake), 1);
        assert_eq!(fake.guest_identity.lock().unwrap()[0]["forked"], true);
        end(&runtime, JOB2, client, task).await;
    }
}

#[tokio::test]
async fn a_copied_disk_that_never_booted_is_no_donor_and_is_evicted_under_pressure() {
    let (runtime, fake, _storage, mut c, disk) = end_during_copy("cancel").await;
    c.jti = JOB2.into();
    c.workspace_key_hash = Some(motor_lease::base64url(&[7; 32]));
    claim(&runtime, &c);
    let mut host = runtime.host.lock().unwrap();
    let plan = host.job_fork_plan(JOB2, ROOT).unwrap().unwrap();
    assert_eq!(plan.request.donor_ids, ["donor"]);
    host.release_job_fork(&plan);

    let storage = host.snapshot.per_job.disks[&disk].storage.clone().unwrap();
    assert_eq!(storage.growth_reservation_bytes, 0);
    fake.capacity_available.store(true, Ordering::SeqCst);
    *fake.workspace_free.lock().unwrap() = Some(0);
    host.enforce_storage();
    host.reserve_operator_storage("test", 1, 60, unix_ms)
        .unwrap();
    assert!(host.snapshot.per_job.disks[&disk].deleted);
    assert!(host.snapshot.per_job.disks[&disk].have.is_empty());
    assert!(fake
        .calls
        .lock()
        .unwrap()
        .contains(&format!("delete:{disk}")));
}

#[tokio::test]
async fn a_new_connection_reuses_a_finished_or_running_copy() {
    for running in [false, true] {
        let (runtime, fake, _storage, c, id) = setup();
        full_donor(&runtime, "donor");
        if running {
            hold_boot(&fake, "fork");
        }
        let (mut client, task) = start(runtime.clone(), c.clone(), id).await;
        greet(&mut client).await;
        send_have(&mut client).await;
        if running {
            fake.entered.notified().await;
        } else {
            assert_held(&next_type(&mut client, "have_reply").await, "donor");
        }
        // Lose the connection without the host settling its job.
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        drop(client);

        let (mut client, task) = start(runtime.clone(), c, id).await;
        greet(&mut client).await;
        send_have(&mut client).await;
        if running {
            next_type(&mut client, "heartbeat").await;
            open_gate(&fake);
        }
        assert_held(&next_type(&mut client, "have_reply").await, "donor");
        send_run(&mut client, JOB, ROOT).await;
        next_type(&mut client, "output").await;
        assert_eq!(copies(&fake), 1, "running={running}");
        end(&runtime, JOB, client, task).await;
    }
}

#[tokio::test]
async fn two_jobs_of_one_new_workspace_share_one_copy() {
    let (runtime, fake, _storage, c, id) = setup();
    full_donor(&runtime, "donor");
    hold_boot(&fake, "fork");
    let mut second = c.clone();
    second.jti = JOB2.into();
    let second_id = claim(&runtime, &second);
    let (mut client, task) = start(runtime.clone(), c, id).await;
    greet(&mut client).await;
    send_have(&mut client).await;
    fake.entered.notified().await;
    let (mut other, other_task) = start(runtime.clone(), second, second_id).await;
    greet(&mut other).await;
    send_have(&mut other).await;
    next_type(&mut other, "heartbeat").await;
    open_gate(&fake);
    assert_held(&next_type(&mut client, "have_reply").await, "donor");
    assert_held(&next_type(&mut other, "have_reply").await, "donor");
    assert_eq!(copies(&fake), 1);
    // Neither job boots in this test; only the answers matter.
    for task in [task, other_task] {
        task.abort();
    }
}

#[tokio::test]
async fn a_used_workspace_is_answered_from_its_record_without_a_copy() {
    let (runtime, fake, _storage, c, id) = setup();
    full_donor(&runtime, "donor");
    existing_workspace(&runtime, JOB);
    let (mut client, task) = start(runtime.clone(), c, id).await;
    greet(&mut client).await;
    send_have(&mut client).await;
    assert_nothing_held(&next_type(&mut client, "have_reply").await);
    send_run(&mut client, JOB, ROOT).await;
    next_type(&mut client, "output").await;
    assert_eq!(copies(&fake), 0);
    end(&runtime, JOB, client, task).await;
}

/// A host that starts again from what the first one saved.
fn restarted(runtime: Arc<Runtime>, fake: &Arc<Fake>, storage: &Arc<Storage>) -> Arc<Runtime> {
    let settings = runtime.host.lock().unwrap().settings.clone();
    drop(runtime);
    let (journal, snapshot) = crate::journal::FileJournal::open(storage.root.path()).unwrap();
    let mut host = Host::new(BTreeMap::new(), snapshot, Box::new(journal));
    host.settings = settings;
    host.record_host_resources(HostResources {
        at_ms: unix_ms(),
        job_vm_headroom_mib: u64::MAX,
        available_mem_mib: 1000,
        vcpu_ceiling: 2,
        permit_budget: 4,
    });
    let runtime = Runtime::with_job_resources("host".into(), host, fake.clone(), storage.clone());
    runtime
        .configure_job_resolvers(vec!["1.1.1.1".into()])
        .unwrap();
    runtime.recover_jobs().unwrap();
    runtime
}

#[tokio::test]
async fn a_restart_between_copy_and_boot_keeps_a_recorded_copy_and_promises_no_lost_one() {
    for recorded in [true, false] {
        let (runtime, fake, storage, mut c, id) = setup();
        full_donor(&runtime, "donor");
        fake.fork_reply_lost.store(!recorded, Ordering::SeqCst);
        let (mut client, task) = start(runtime.clone(), c.clone(), id).await;
        greet(&mut client).await;
        send_have(&mut client).await;
        let reply = next_type(&mut client, "have_reply").await;
        if recorded {
            assert_held(&reply, "donor");
        } else {
            assert_nothing_held(&reply);
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        drop(client);

        let runtime = restarted(runtime, &fake, &storage);
        assert!(runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].ended);
        c.jti = JOB2.into();
        let id = claim(&runtime, &c);
        let (mut client, task) = start(runtime.clone(), c, id).await;
        greet(&mut client).await;
        send_have(&mut client).await;
        let reply = next_type(&mut client, "have_reply").await;
        if recorded {
            assert_held(&reply, "donor");
            assert_eq!(copies(&fake), 1);
        } else {
            // The helper refuses to replace the unrecorded copy it made.
            assert_nothing_held(&reply);
            assert_eq!(copies(&fake), 2);
        }
        send_run(&mut client, JOB2, ROOT).await;
        next_type(&mut client, "output").await;
        assert_eq!(copies(&fake), if recorded { 1 } else { 3 });
        assert_eq!(fake.guest_identity.lock().unwrap()[0]["forked"], true);
        end(&runtime, JOB2, client, task).await;
    }
}
