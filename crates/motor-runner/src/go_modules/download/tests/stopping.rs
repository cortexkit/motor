use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst},
    mpsc::{self, Receiver, Sender},
};

use super::*;

const GUARD: Duration = Duration::from_secs(8);

struct Clock {
    start: Instant,
    seconds: AtomicU64,
}

impl Clock {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            seconds: AtomicU64::new(0),
        }
    }

    fn now(&self) -> Instant {
        self.start + Duration::from_secs(self.seconds.load(SeqCst))
    }

    fn advance(&self, by: Duration) {
        self.seconds.fetch_add(by.as_secs(), SeqCst);
    }
}

fn control<'a>(
    clock: &Clock,
    now: &'a (dyn Fn() -> Instant + Sync),
    stop: &'a (dyn Fn() -> io::Result<()> + Sync),
    enclosing: u64,
) -> Control<'a> {
    Control {
        stop,
        now,
        enclosing_deadline: clock.start + Duration::from_secs(enclosing),
        deadline: clock.start + Duration::from_secs(enclosing.min(180)),
    }
}

#[test]
fn engine_stop_keeps_its_type_without_forwarding_arbitrary_error_text() {
    use crate::setup_control::{self, SetupControl, StopReason};
    let setup = Arc::new(SetupControl::new());
    let stop = setup_control::scope(setup.clone(), setup_control::stop_check);
    setup.stop(StopReason::JobEnded);
    let control = Control::new(&stop, Instant::now() + GUARD);
    assert!(setup_control::is_stopped(
        &check_setup(&control).unwrap_err()
    ));
    let err = input_warning(&control, control.check().unwrap_err()).unwrap_err();
    assert!(setup_control::is_stopped(&err));
    let unknown = stop_error(io::Error::new(io::ErrorKind::Interrupted, SIGNED));
    assert_eq!(unknown.to_string(), "Go preparation stopped");
}

#[test]
fn step_cutoff_keeps_verified_graph_metadata_and_discards_scratch() {
    let fixture = Fixture::project(true, &[(A, MOD)], &[(A, MOD, true)]);
    let clock = Arc::new(Clock::new());
    let now = || clock.now();
    let control = control(&clock, &now, &|| Ok(()), 300);
    let mut fake = Fake::default();
    fake.mod_ok(A, MOD);
    let time = clock.clone();
    fake.route(url(A, "zip"), move |wait| {
        assert_eq!(wait, Duration::from_secs(5));
        time.advance(Duration::from_secs(180));
        Ok(Reply::ok(zip(A)))
    });
    let result = fixture
        .controlled(&fake, &control, transfer::MAX_DOWNLOADED)
        .unwrap();
    fixture.assert_outcome(result, &[(A, META)], &["preparation time limit"]);
    fake.assert_calls(&[url(A, "mod"), url(A, "zip")]);
}

#[test]
fn cancellation_at_final_publication_rolls_back_the_proxy() {
    let fixture = Fixture::ordinary(&[(A, MOD)]);
    let mut fake = Fake::default();
    fake.mod_ok(A, MOD);
    fake.zip_ok(A);
    let stopped = AtomicBool::new(false);
    let proxy = fixture.home.path().join("go-proxy");
    let stop = || {
        if proxy.exists() {
            stopped.store(true, SeqCst);
        }
        if stopped.load(SeqCst) {
            Err(io::Error::new(io::ErrorKind::Interrupted, SIGNED))
        } else {
            Ok(())
        }
    };
    let control = super::super::super::input_tests::control(&stop);
    let error = fixture
        .controlled(&fake, &control, transfer::MAX_DOWNLOADED)
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(error.to_string(), "Go preparation stopped");
    fixture.assert_files(&[]);
    fake.assert_calls(&[url(A, "mod"), url(A, "zip")]);
}

#[test]
fn late_request_leaves_room_for_the_captured_body_wait() {
    check_late_request(true);
}

#[test]
fn blocking_read_that_no_longer_fits_stops_before_entering_the_body() {
    check_late_request(false);
}

fn check_late_request(wait_fits: bool) {
    let fixture = Fixture::project(true, &[(A, MOD)], &[(A, MOD, true)]);
    let clock = Arc::new(Clock::new());
    let now = || clock.now();
    let control = control(&clock, &now, &|| Ok(()), 90);
    let mut fake = Fake::default();
    let time = clock.clone();
    fake.route(url(A, "mod"), move |_| {
        Ok(Reply::body(NearDeadline {
            bytes: Cursor::new(description(A, MOD).into_bytes()),
            clock: time.clone(),
        }))
    });
    let time = clock.clone();
    fake.route(url(A, "zip"), move |wait| {
        assert_eq!(wait, Duration::from_secs(2));
        time.advance(wait);
        if wait_fits {
            Ok(Reply::ok(zip(A)))
        } else {
            // The caller can resume late even after the header wait ends.
            time.advance(Duration::from_secs(1));
            Ok(Reply::body(Unreadable))
        }
    });
    let result = fixture
        .controlled(&fake, &control, transfer::MAX_DOWNLOADED)
        .unwrap();
    if wait_fits {
        fixture.assert_outcome(result, &[(A, FULL)], &[]);
    } else {
        fixture.assert_outcome(result, &[(A, META)], &["preparation time limit"]);
    }
    assert!(control.check_setup().is_ok());
    fake.assert_calls(&[url(A, "mod"), url(A, "zip")]);
}

struct NearDeadline {
    bytes: Cursor<Vec<u8>>,
    clock: Arc<Clock>,
}

impl Read for NearDeadline {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.bytes.read(buf)?;
        if count == 0 {
            self.clock.advance(Duration::from_secs(86));
        }
        Ok(count)
    }
}

struct Unreadable;
impl Read for Unreadable {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        panic!("the full captured timeout no longer fits")
    }
}

#[test]
fn stalled_headers_and_body_stop_on_cancellation_and_enclosing_expiry() {
    for (mid_body, expires) in [(false, false), (true, false), (false, true), (true, true)] {
        let fixture = Fixture::project(true, &[(A, MOD)], &[(A, MOD, true)]);
        let clock = Arc::new(Clock::new());
        let now = || clock.now();
        let cancelled = AtomicBool::new(false);
        let stop = || {
            if cancelled.load(SeqCst) {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "private setup detail",
                ))
            } else {
                Ok(())
            }
        };
        let control = control(&clock, &now, &stop, if expires { 90 } else { 300 });
        let mut fake = Fake::default();
        if expires {
            let time = clock.clone();
            fake.route(url(A, "mod"), move |_| {
                Ok(Reply::body(NearDeadline {
                    bytes: Cursor::new(description(A, MOD).into_bytes()),
                    clock: time.clone(),
                }))
            });
        } else {
            fake.mod_ok(A, MOD);
        }
        let (entered, observed) = mpsc::channel();
        let (release, blocked) = mpsc::sync_channel(0);
        let active = Arc::new(AtomicUsize::new(0));
        let stall = Arc::new(Stall {
            entered,
            blocked: Mutex::new(blocked),
            active: active.clone(),
        });
        fake.route(url(A, "zip"), move |wait| {
            if mid_body {
                Ok(Reply::body(StalledBody {
                    sent_prefix: false,
                    stall: stall.clone(),
                    wait,
                }))
            } else {
                stall.wait(wait);
                Err(Problem::Transport)
            }
        });
        thread::scope(|scope| {
            let (done, result) = mpsc::sync_channel(1);
            let (fixture, fake, control) = (&fixture, &fake, &control);
            scope.spawn(move || {
                done.send(fixture.controlled(fake, control, transfer::MAX_DOWNLOADED))
                    .unwrap();
            });
            let wait = observed.recv_timeout(GUARD).unwrap();
            assert_eq!(wait, Duration::from_secs(if expires { 2 } else { 5 }));
            assert_eq!(active.load(SeqCst), 1);
            let scratch = fixture.home.path().join(".go-proxy-staging/.scratch");
            let bytes = fs::metadata(scratch.join("2")).unwrap().len();
            assert_eq!(bytes, u64::from(mid_body));
            assert!(!fixture.home.path().join("go-proxy").exists());
            assert!(result.try_recv().is_err());
            let stopped_at = clock.now();
            if !expires {
                cancelled.store(true, SeqCst);
            }
            clock.advance(wait);
            if expires {
                assert!(control.check_setup().is_ok());
                // Let the enclosing deadline actually expire before the worker
                // resumes. One granted wait alone does not reach that deadline.
                clock.advance(control.enclosing_deadline - clock.now());
                assert_eq!(
                    control.check_setup().unwrap_err().kind(),
                    io::ErrorKind::TimedOut
                );
            }
            release.send(()).unwrap();
            let error = result.recv_timeout(GUARD).unwrap().err().unwrap();
            assert_eq!(
                error.kind(),
                if expires {
                    io::ErrorKind::TimedOut
                } else {
                    io::ErrorKind::Interrupted
                }
            );
            assert_eq!(error.to_string(), "Go preparation stopped");
            assert!(clock.now() - stopped_at <= Duration::from_secs(10));
            assert_eq!(active.load(SeqCst), 0);
            fixture.assert_files(&[]);
        });
        fake.assert_calls(&[url(A, "mod"), url(A, "zip")]);
    }
}

#[test]
fn client_startup_that_spends_the_remaining_headroom_refuses_to_send() {
    struct SlowStartup<'a>(&'a Clock);
    impl Transport for SlowStartup<'_> {
        fn for_wait(&self, wait: Duration) -> Result<Option<Self>, Problem> {
            assert_eq!(wait, Duration::from_secs(2));
            self.0.advance(Duration::from_secs(3));
            Ok(None)
        }

        fn get(&self, _: Url, _: Duration) -> Result<impl Response, Problem> {
            Err::<Reply, _>(Problem::Internal)
        }
    }

    let clock = Clock::new();
    let now = || clock.now();
    let control = control(&clock, &now, &|| Ok(()), 4);
    assert_eq!(
        transfer::fetch(
            &SlowStartup(&clock),
            &control,
            &Budget::new(1),
            &zip_request(),
            &mut io::sink(),
        ),
        Err(Problem::StepLimit)
    );
    assert!(control.check_setup().is_ok());
}

#[test]
fn three_failed_storage_hops_trip_the_transfer_cutoff() {
    let mut fake = Fake::default();
    fake.route(url(A, "zip"), |_| Ok(Reply::redirect(SIGNED)));
    fake.route(SIGNED, |_| Err(Problem::Transport));
    let control = Control::new(&|| Ok(()), Instant::now() + GUARD);
    let budget = Budget::new(1);
    let request = zip_request();
    for expected in [None, None, Some(Problem::TransportCutoff)] {
        assert_eq!(
            transfer::fetch(&&fake, &control, &budget, &request, &mut io::sink()),
            Err(Problem::Transport)
        );
        assert_eq!(budget.cutoff(), expected);
    }
    assert_eq!(
        transfer::fetch(&&fake, &control, &budget, &request, &mut io::sink()),
        Err(Problem::TransportCutoff)
    );
    let expected: Vec<_> = (0..3)
        .flat_map(|_| [url(A, "zip"), SIGNED.into()])
        .collect();
    fake.assert_calls(&expected);
}

fn zip_request() -> Request {
    Request {
        kind: RequestKind::Zip,
        pin: super::super::super::manifest::ModuleVersion {
            path: A.into(),
            version: VERSION.into(),
        },
        escaped: name::escape_pin(A, VERSION).unwrap(),
        h1: String::new(),
    }
}

#[test]
fn four_workers_drain_and_three_consecutive_failures_admit_no_next_request() {
    let children = [
        B,
        "github.com/org/c",
        "github.com/org/d",
        "github.com/org/e",
        "github.com/org/f",
    ];
    let manifest = children
        .iter()
        .map(|module| format!("require {module} {VERSION}\n"))
        .collect::<String>();
    let mut pins = vec![(A, manifest.as_str(), true)];
    pins.extend(children.map(|module| (module, MOD, true)));
    let fixture = Fixture::project(true, &[(A, &manifest)], &pins);
    let mut fake = Fake::default();
    fake.mod_ok(A, &manifest);
    let (active, started) = mpsc::channel();
    let mut releases = Vec::new();
    for (index, module) in children[..4].iter().enumerate() {
        let (release, blocked) = mpsc::sync_channel(0);
        releases.push(release);
        let (active, blocked) = (active.clone(), Mutex::new(blocked));
        fake.route(url(module, "mod"), move |_| {
            active.send(index).unwrap();
            blocked.lock().unwrap().recv_timeout(GUARD).unwrap();
            Err(Problem::Transport)
        });
    }
    thread::scope(|scope| {
        let handle = scope.spawn(|| fixture.run(&fake));
        let starts = (0..4)
            .map(|_| started.recv_timeout(GUARD).unwrap())
            .collect::<BTreeSet<_>>();
        assert_eq!(starts, BTreeSet::from([0, 1, 2, 3]));
        // All four requests are already in flight; none of their failures may
        // admit the fifth child or queue a ZIP for the root.
        for release in releases {
            release.send(()).unwrap();
        }
        let result = handle.join().unwrap();
        fixture.assert_outcome(
            result,
            &[(A, META)],
            &["proxy transport failure", "transport failure cutoff"],
        );
    });
    let mut expected = vec![url(A, "mod")];
    expected.extend(children[..4].iter().map(|module| url(module, "mod")));
    fake.assert_calls(&expected);
}

struct Stall {
    entered: Sender<Duration>,
    blocked: Mutex<Receiver<()>>,
    active: Arc<AtomicUsize>,
}

impl Stall {
    fn wait(&self, wait: Duration) {
        self.active.fetch_add(1, SeqCst);
        self.entered.send(wait).unwrap();
        self.blocked.lock().unwrap().recv_timeout(GUARD).unwrap();
        self.active.fetch_sub(1, SeqCst);
    }
}

struct StalledBody {
    sent_prefix: bool,
    stall: Arc<Stall>,
    wait: Duration,
}

impl Read for StalledBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.sent_prefix {
            self.sent_prefix = true;
            buf[0] = b'P';
            return Ok(1);
        }
        self.stall.wait(self.wait);
        Err(io::Error::new(io::ErrorKind::TimedOut, SIGNED))
    }
}
