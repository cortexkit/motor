use super::*;
use crate::{Machine, Peer};
use std::{
    io::Write,
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
};

struct FencedMachine(crate::config::Config);

impl FencedMachine {
    fn new(missing: bool) -> Self {
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("../../../fixtures/helper.json")).unwrap();
        if missing {
            value.as_object_mut().unwrap().remove("uplink");
        } else {
            value["uplink"] = serde_json::json!("bad/name");
        }
        Self(serde_json::from_value(value).unwrap())
    }
}

impl Machine for FencedMachine {
    fn reconcile(&mut self) -> Result<()> {
        self.0.validate_resources()?;
        super::super::tenant_network::reconciliation_tests::fenced_startup(&self.0)?
            .serve_cleanup();
        Ok(())
    }
}

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let root = cortexkit_test_support::scratch_root().join(format!(
            "hs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::create_dir_all(&root).unwrap();
        Self(root)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn invalid_or_missing_uplink_binds_fences_and_serves_requests() {
    for missing in [false, true] {
        let scratch = Scratch::new();
        let socket = scratch.0.join("helper.sock");
        let (helper, listener) =
            initialize_helper(FencedMachine::new(missing), vec![1000], &socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let service = Service::new(&helper.lock().unwrap());
            let id = service.connections.connect(test_peer()).unwrap();
            connection_loop(
                &helper,
                &service,
                &|op, _| {
                    assert!(matches!(op, crate::job::Operation::Exits));
                    Ok(Response::new(Reply::JobExits { exits: vec![] }))
                },
                id,
                stream,
            )
            .unwrap();
        });
        let stream = UnixStream::connect(&socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = BufReader::new(stream);
        writeln!(client.get_mut(), "{{\"op\":\"job_exits\"}}").unwrap();
        assert_eq!(receive(&mut client).unwrap()["result"], "job_exits");
        drop(client);
        server.join().unwrap();
    }
}

/// Holds the Helper lock inside an image operation until released.
struct BlockingMachine {
    entered: Sender<()>,
    release: Receiver<()>,
}

impl Machine for BlockingMachine {
    fn reconcile(&mut self) -> Result<()> {
        Ok(())
    }
    fn images(&mut self, _: crate::images::Operation) -> Result<Response> {
        self.entered.send(()).unwrap();
        self.release.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(Response::new(Reply::Ok))
    }
}

struct IdleMachine;
impl Machine for IdleMachine {
    fn reconcile(&mut self) -> Result<()> {
        Ok(())
    }
}

fn idle_service() -> (Arc<Mutex<Helper<IdleMachine>>>, Arc<Service>) {
    let helper = Arc::new(Mutex::new(Helper::new(IdleMachine, vec![1000]).unwrap()));
    let service = Arc::new(Service::new(&helper.lock().unwrap()));
    (helper, service)
}

fn test_peer() -> Peer {
    Peer {
        uid: 1000,
        gid: 1000,
    }
}

fn jobs() -> super::super::job::LinuxJobs {
    let config = serde_json::from_str(include_str!("../../../fixtures/helper.json")).unwrap();
    super::super::job::LinuxJobs::new(&config)
}

fn receive(client: &mut BufReader<UnixStream>) -> std::io::Result<serde_json::Value> {
    let mut line = String::new();
    client.read_line(&mut line)?;
    Ok(serde_json::from_str(&line).unwrap())
}

#[test]
fn blocked_image_work_does_not_delay_registration_or_job_exits_and_gates_still_refuse() {
    let (entered, entering) = mpsc::channel();
    let (release, releasing) = mpsc::channel();
    let helper = Arc::new(Mutex::new(
        Helper::new(
            BlockingMachine {
                entered,
                release: releasing,
            },
            vec![1000],
        )
        .unwrap(),
    ));
    let service = Arc::new(Service::new(&helper.lock().unwrap()));
    let removal = {
        let helper = helper.clone();
        std::thread::spawn(move || {
            helper
                .lock()
                .unwrap()
                .handle_authorized(
                    test_peer(),
                    Request::RemoveJobImages {
                        generation: "gen-1".into(),
                    },
                )
                .unwrap();
        })
    };
    entering.recv_timeout(Duration::from_secs(1)).unwrap();

    let (client, stream) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let mut client = BufReader::new(client);
    let worker = {
        let helper = helper.clone();
        let service = service.clone();
        std::thread::spawn(move || {
            // Registration must work while the Helper lock is held.
            let id = service.connections.connect(test_peer()).unwrap();
            let jobs = Mutex::new(jobs());
            connection_loop(
                &helper,
                &service,
                &|op, peer| jobs.lock().unwrap().handle(op, peer),
                id,
                stream,
            )
            .unwrap();
        })
    };
    writeln!(client.get_mut(), "{{\"op\":\"job_exits\"}}").unwrap();
    let reply = receive(&mut client);
    // Release the image work even if the bounded read failed, so the test's
    // failure cannot strand a worker holding the Helper lock.
    release.send(()).unwrap();
    removal.join().unwrap();
    assert_eq!(
        reply.expect("job_exits must reply within 1 s despite the image work")["result"],
        "job_exits"
    );

    assert!(service
        .connections
        .connect(Peer { uid: 999, gid: 999 })
        .is_err());
    let (unknown, stream) = UnixStream::pair().unwrap();
    unknown
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let mut unknown = BufReader::new(unknown);
    let refused = {
        let helper = helper.clone();
        let service = service.clone();
        std::thread::spawn(move || {
            connection_loop(
                &helper,
                &service,
                &|_, _| panic!("unauthorized work"),
                u64::MAX,
                stream,
            )
            .unwrap()
        })
    };
    writeln!(unknown.get_mut(), "{{\"op\":\"job_exits\"}}").unwrap();
    assert_eq!(
        receive(&mut unknown).unwrap()["message"],
        "connection is not authorised"
    );
    drop(unknown);
    refused.join().unwrap();

    service.connections.stop();
    writeln!(client.get_mut(), "{{\"op\":\"job_exits\"}}").unwrap();
    assert_eq!(
        receive(&mut client).unwrap()["message"],
        "helper is stopping"
    );
    drop(client);
    worker.join().unwrap();
}

#[test]
fn shutdown_waits_for_paused_start_and_refuses_previously_authorized_lifecycle() {
    let (stopped, stopping) = mpsc::channel();
    let (helper, service) = idle_service();
    let id = service.connections.connect(test_peer()).unwrap();
    let peer = service.connections.authorize(id).unwrap();
    let (paused, pausing) = mpsc::channel();
    let (resume, resuming) = mpsc::channel();
    let jobs = Arc::new(Mutex::new(jobs()));
    jobs.lock()
        .unwrap()
        .pause_exit_at(super::super::job::ExitStep::Captured, move || {
            paused.send(()).unwrap();
            resuming.recv_timeout(Duration::from_secs(5)).unwrap();
        });
    let start = crate::job::Start {
        kind: crate::job::VmKind::Job,
        job_id: crate::job::test_id(9),
        account: "a".into(),
        workspace_disk_id: "disk".into(),
        image_generation_id: "gen".into(),
        vcpus: 1,
        memory_mib: 128,
        burst_mib: None,
        cache_write_blocked: false,
    };
    let start_worker = {
        let service = service.clone();
        let jobs = jobs.clone();
        std::thread::spawn(move || {
            service
                .job(crate::job::Operation::Start(start), peer, &|_, _| {
                    // The test pauses at the exit hook instead of booting a VM;
                    // the service gate must cover the entire operation.
                    jobs.lock()
                        .unwrap()
                        .exit_checkpoint(super::super::job::ExitStep::Captured)?;
                    Ok(Response::new(Reply::Ok))
                })
                .unwrap()
        })
    };
    pausing.recv_timeout(Duration::from_secs(1)).unwrap();
    let shutdown = {
        let helper = helper.clone();
        let service = service.clone();
        std::thread::spawn(move || {
            let _guard = service.shutdown(&helper);
            stopped.send(()).unwrap();
        })
    };
    // Wait for the shutdown's stopping publication, not a scheduling delay.
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while service.connections.check_running().is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "shutdown did not set stopping"
        );
        std::thread::yield_now();
    }
    assert!(
        stopping.recv_timeout(Duration::from_millis(100)).is_err(),
        "shutdown passed an in-flight start"
    );
    let queued = {
        let service = service.clone();
        std::thread::spawn(move || {
            service.job(
                crate::job::Operation::Stop(crate::job::test_id(9)),
                peer,
                &|_, _| panic!("stopped lifecycle work reached the plane"),
            )
        })
    };
    resume.send(()).unwrap();
    start_worker.join().unwrap();
    stopping.recv_timeout(Duration::from_secs(1)).unwrap();
    shutdown.join().unwrap();
    assert_eq!(
        queued.join().unwrap().err().unwrap().0,
        "helper is stopping"
    );
}

#[test]
fn shutdown_does_not_wait_for_a_paused_exit_collector() {
    let (stopped, stopping) = mpsc::channel();
    let (helper, service) = idle_service();
    let base = cortexkit_test_support::ScratchDir::new("paused-exit-shutdown");
    let jobs = Arc::new(super::super::job::tests::empty_exit_fixture(&base));
    let (paused, pausing) = mpsc::channel();
    let (resume, resuming) = mpsc::channel();
    jobs.pause_exit_at(super::super::job::ExitStep::Captured, move || {
        paused.send(()).unwrap();
        resuming.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let watcher = jobs.start_exit_watcher();
    pausing.recv_timeout(Duration::from_secs(2)).unwrap();
    let shutdown = {
        let helper = helper.clone();
        let service = service.clone();
        std::thread::spawn(move || {
            let _guard = service.shutdown(&helper);
            stopped.send(()).unwrap();
        })
    };
    let result = stopping.recv_timeout(Duration::from_millis(200));
    resume.send(()).unwrap();
    shutdown.join().unwrap();
    drop(jobs);
    watcher.join().unwrap();
    result.expect("shutdown waited for an exit collector");
}
