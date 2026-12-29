//! Stopping a job's preparation.
//!
//! A job's preparation runs on one thread and spends nearly all of its time
//! waiting for Git, Cargo, package managers and permission tools. This module
//! lets another thread end that wait: the scheduler when the job is cancelled,
//! and the preparation watchdog when the whole preparation has run too long.
//!
//! The control of the running preparation is a thread-local value, so the many
//! functions that start a subprocess need no extra parameter. They call
//! [`output`] instead of [`Command::output`]. On any other thread, such as
//! maintenance or a request handler, [`output`] is exactly `Command::output`.
//!
//! After a stop, starting another subprocess fails at once, so the preparation
//! unwinds quickly. Cleanup that must run anyway is wrapped in [`cleanup`].

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    io::{self, Read, Write},
    process::{Command, ExitStatus, Output, Stdio},
    sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, TryLockError},
    time::{Duration, Instant},
};

/// How long a subprocess may use to end by itself after SIGTERM. Git removes
/// its lock files in that time; a lock file left behind in a shared mirror
/// would fail every later update of that ref. Git needs milliseconds for it,
/// but on a machine short of memory or disk time they can become seconds.
#[cfg(unix)]
const TERMINATE_GRACE: Duration = Duration::from_secs(5);

/// How long to wait for the killed descendants of a subprocess to disappear.
/// They already received SIGKILL, so a longer wait only means that nobody
/// collects the exit status of orphans on this machine.
#[cfg(unix)]
const DESCENDANTS_GRACE: Duration = Duration::from_secs(5);

/// How often a lock held by another preparation is tried again. A blocking
/// lock call could not be ended by a stop.
const LOCK_RETRY: Duration = Duration::from_millis(10);

/// What the preparation is doing, in words a caller understands. The names of
/// the individual operations stay in the runner's log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    CopyingFiles,
    RestoringAccess,
    SnapshottingSiblings,
    InstallingPackages,
    FetchingCrates,
}

impl Step {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::CopyingFiles => "copying files",
            Self::RestoringAccess => "restoring access",
            Self::SnapshottingSiblings => "snapshotting sibling checkouts",
            Self::InstallingPackages => "installing packages",
            Self::FetchingCrates => "fetching crates",
        }
    }

    /// The step an operation in the runner's log belongs to. An operation that
    /// is not listed belongs to the step around it.
    fn of(operation: &str) -> Option<Self> {
        Some(match operation {
            "populate workspace" | "verify workspace tree" | "dissociate checkout" => {
                Self::CopyingFiles
            }
            "restore workspace access" => Self::RestoringAccess,
            "prepare sibling snapshots" | "dissociate sibling snapshot" => {
                Self::SnapshottingSiblings
            }
            "prepare javascript dependencies"
            | "prepare Go dependencies"
            | "prepare sibling snapshot javascript dependencies"
            | "JavaScript install" => Self::InstallingPackages,
            "fetch cargo dependencies" | "Cargo prefetch" | "dependency_mirror" => {
                Self::FetchingCrates
            }
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopReason {
    /// The job already has its terminal record, for example after a cancel.
    JobEnded,
    /// The preparation as a whole used up its time.
    Limit,
}

/// The error of an operation that a stop ended or prevented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stopped {
    pub(crate) reason: StopReason,
    pub(crate) step: Step,
}

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "preparing the checkout was stopped in the step \"{}\"",
            self.step.label()
        )
    }
}

impl std::error::Error for Stopped {}

impl From<Stopped> for io::Error {
    fn from(stopped: Stopped) -> Self {
        io::Error::new(io::ErrorKind::Interrupted, stopped)
    }
}

pub(crate) fn is_stopped(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|source| source.is::<Stopped>())
}

enum Event {
    #[cfg(unix)]
    Exited,
    Stdout(io::Result<Vec<u8>>),
    Stderr(io::Result<Vec<u8>>),
    Written(io::Result<()>),
    Stop(Stopped),
}

struct State {
    step: Step,
    stopped: Option<Stopped>,
    next: u64,
    commands: BTreeMap<u64, mpsc::Sender<Event>>,
}

pub(crate) struct SetupControl {
    state: Mutex<State>,
    changed: Condvar,
    deadline: Option<Instant>,
}

impl SetupControl {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                step: Step::CopyingFiles,
                stopped: None,
                next: 0,
                commands: BTreeMap::new(),
            }),
            changed: Condvar::new(),
            deadline: None,
        }
    }

    pub(crate) fn with_deadline(deadline: Instant) -> Self {
        Self {
            deadline: Some(deadline),
            ..Self::new()
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Ends the preparation. Returns at once: the preparation's own thread
    /// ends the running subprocess. The first reason is kept.
    pub(crate) fn stop(&self, reason: StopReason) {
        let mut state = self.state();
        if state.stopped.is_some() {
            return;
        }
        let stopped = Stopped {
            reason,
            step: state.step,
        };
        state.stopped = Some(stopped);
        for command in state.commands.values() {
            let _ = command.send(Event::Stop(stopped));
        }
        self.changed.notify_all();
    }

    pub(crate) fn stopped(&self) -> Option<Stopped> {
        self.state().stopped
    }

    fn check_stopped(&self) -> io::Result<()> {
        match self.stopped() {
            Some(stopped) => Err(stopped.into()),
            None => Ok(()),
        }
    }

    pub(crate) fn step(&self) -> Step {
        self.state().step
    }

    fn register(&self, command: &mpsc::Sender<Event>) -> Registration<'_> {
        let mut state = self.state();
        if let Some(stopped) = state.stopped {
            let _ = command.send(Event::Stop(stopped));
        }
        let id = state.next;
        state.next += 1;
        state.commands.insert(id, command.clone());
        Registration { control: self, id }
    }
}

struct Registration<'a> {
    control: &'a SetupControl,
    id: u64,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.control.state().commands.remove(&self.id);
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<SetupControl>>> = const { RefCell::new(None) };
    static CLEANUP: Cell<bool> = const { Cell::new(false) };
}

/// Runs `work` as the preparation that `control` can stop.
pub(crate) fn scope<T>(control: Arc<SetupControl>, work: impl FnOnce() -> T) -> T {
    struct Reset(Option<Arc<SetupControl>>);
    impl Drop for Reset {
        fn drop(&mut self) {
            CURRENT.replace(self.0.take());
        }
    }
    let _reset = Reset(CURRENT.replace(Some(control)));
    work()
}

/// The control of this thread's preparation, unless the thread is cleaning up
/// or isn't preparing a job.
fn current() -> Option<Arc<SetupControl>> {
    if CLEANUP.get() {
        return None;
    }
    CURRENT.with_borrow(Clone::clone)
}

/// Runs work that a stop must not end: giving back what the preparation took,
/// such as stopping a helper unit or reclaiming a private directory.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn cleanup<T>(work: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            CLEANUP.set(self.0);
        }
    }
    let _reset = Reset(CLEANUP.replace(true));
    work()
}

/// Reports `operation` as what the preparation is doing until the returned
/// value is dropped.
pub(crate) fn enter(operation: &str) -> Option<InStep> {
    let step = Step::of(operation)?;
    let control = CURRENT.with_borrow(Clone::clone)?;
    let previous = std::mem::replace(&mut control.state().step, step);
    Some(InStep { control, previous })
}

pub(crate) struct InStep {
    control: Arc<SetupControl>,
    previous: Step,
}

impl Drop for InStep {
    fn drop(&mut self) {
        self.control.state().step = self.previous;
    }
}

/// Fails once this thread's preparation was stopped. Loops that work for long
/// without a subprocess call this between two files.
pub(crate) fn check() -> io::Result<()> {
    current()
        .as_deref()
        .map_or(Ok(()), SetupControl::check_stopped)
}

/// A platform can have a shorter limit of its own. It cannot give back time
/// already spent copying files or waiting for the setup thread to start.
pub(crate) fn clamp_deadline(platform: Instant) -> Instant {
    current()
        .and_then(|control| control.deadline)
        .map_or(platform, |deadline| deadline.min(platform))
}

/// Capture the current preparation for Go checks, including on worker threads.
/// A check records expiry of the dispatch deadline without waiting for the watchdog.
pub(crate) fn stop_check() -> impl Fn() -> io::Result<()> + Send + Sync {
    let control = current();
    move || {
        let Some(control) = &control else {
            return Ok(());
        };
        if control
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            control.stop(StopReason::Limit);
        }
        control.check_stopped()
    }
}

/// Waits for `duration`, or fails as soon as this thread's preparation is
/// stopped.
pub(crate) fn pause(duration: Duration) -> io::Result<()> {
    let Some(control) = current() else {
        std::thread::sleep(duration);
        return Ok(());
    };
    let state = control.state();
    let (state, _) = control
        .changed
        .wait_timeout_while(state, duration, |state| state.stopped.is_none())
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match state.stopped {
        Some(stopped) => Err(stopped.into()),
        None => Ok(()),
    }
}

/// Repeats `attempt` until it returns a value. A stop ends the wait.
pub(crate) fn wait_for<T>(mut attempt: impl FnMut() -> io::Result<Option<T>>) -> io::Result<T> {
    loop {
        check()?;
        if let Some(value) = attempt()? {
            return Ok(value);
        }
        pause(LOCK_RETRY)?;
    }
}

/// Takes `mutex`. A preparation that waits here for another one can still be
/// stopped. A holder that panicked leaves the lock usable: the data behind
/// these locks are files, and every holder checks them again.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> io::Result<MutexGuard<'_, T>> {
    if current().is_none() {
        return Ok(mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()));
    }
    wait_for(|| match mutex.try_lock() {
        Ok(guard) => Ok(Some(guard)),
        Err(TryLockError::Poisoned(poisoned)) => Ok(Some(poisoned.into_inner())),
        Err(TryLockError::WouldBlock) => Ok(None),
    })
}

/// Takes the exclusive lock on `file`, like [`lock`].
pub(crate) fn lock_file(file: &std::fs::File) -> io::Result<()> {
    if current().is_none() {
        return fs2::FileExt::lock_exclusive(file);
    }
    wait_for(|| match fs2::FileExt::try_lock_exclusive(file) {
        Ok(()) => Ok(Some(())),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(None)
        }
        Err(error) => Err(error),
    })
}

/// Runs `command` and collects its output. In a preparation, a stop kills the
/// command with everything it started.
pub(crate) fn output(command: &mut Command) -> io::Result<Output> {
    match current() {
        Some(control) => run(Some(&control), command, None, Bounds::default()),
        None => command.output(),
    }
}

/// [`output`] with `input` on the command's standard input.
///
/// The input is written while the output is read. A command can write more
/// than a pipe holds before it reads all of its input: Git warns about every
/// path it is given ("CRLF will be replaced by LF"). It then stops reading
/// until somebody reads its warnings.
pub(crate) fn output_with_input(command: &mut Command, input: &[u8]) -> io::Result<Output> {
    run(
        current().as_deref(),
        command,
        Some(input),
        Bounds::default(),
    )
}

/// [`output`] with a limit of its own, which holds outside a preparation too.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn output_within(command: &mut Command, limit: Duration) -> io::Result<Output> {
    let bounds = Bounds {
        deadline: Some(Instant::now() + limit),
        ..Bounds::default()
    };
    run(current().as_deref(), command, None, bounds)
}

/// Reads only bounded stdout, without retaining diagnostics from untrusted input.
/// An explicit stop check also works when there is no thread-local preparation.
pub(crate) fn output_bounded(
    command: &mut Command,
    deadline: Instant,
    max_bytes: usize,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<Output> {
    let bounds = Bounds {
        deadline: Some(deadline),
        stdout: Some(max_bytes),
        check: Some(check),
    };
    run(current().as_deref(), command, None, bounds)
}

#[derive(Default)]
struct Bounds<'a> {
    deadline: Option<Instant>,
    stdout: Option<usize>,
    check: Option<&'a dyn Fn() -> io::Result<()>>,
}

impl Bounds<'_> {
    fn check(&self) -> io::Result<()> {
        if let Some(check) = self.check {
            check()?;
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "command deadline reached",
            ));
        }
        Ok(())
    }
}

fn run(
    control: Option<&SetupControl>,
    command: &mut Command,
    input: Option<&[u8]>,
    bounds: Bounds<'_>,
) -> io::Result<Output> {
    if let Some(stopped) = control.and_then(SetupControl::stopped) {
        return Err(stopped.into());
    }
    if input.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    bounds.check()?;
    command
        .stdout(Stdio::piped())
        .stderr(if bounds.stdout.is_some() {
            Stdio::null()
        } else {
            Stdio::piped()
        });
    let mut process = Process::spawn(command)?;
    let (events, received) = mpsc::channel();
    let registration = control.map(|control| control.register(&events));
    let result = process
        .attach(&events, input, bounds.stdout)
        .and_then(|()| collect(&mut process, &received, input.is_some(), &bounds));
    drop(registration);
    match result {
        Ok((stdout, stderr, written)) => {
            let status = process.reap()?;
            // A command that failed early closes its input. Its own message
            // is then worth more than the broken pipe.
            if status.success() {
                written?;
            }
            Ok(Output {
                status,
                stdout,
                stderr,
            })
        }
        Err(error) => {
            process.end(&received);
            Err(error)
        }
    }
}

type Collected = (Vec<u8>, Vec<u8>, io::Result<()>);

/// Waits until the command has exited and all of its output was read.
fn collect(
    process: &mut Process,
    received: &mpsc::Receiver<Event>,
    has_input: bool,
    bounds: &Bounds<'_>,
) -> io::Result<Collected> {
    let (mut stdout, mut stderr) = (None, bounds.stdout.map(|_| Vec::new()));
    let mut written = (!has_input).then_some(Ok(()));
    let mut exited = false;
    loop {
        bounds.check()?;
        if exited && stdout.is_some() && stderr.is_some() && written.is_some() {
            return Ok((
                stdout.unwrap_or_default(),
                stderr.unwrap_or_default(),
                written.unwrap_or(Ok(())),
            ));
        }
        let remaining = bounds
            .deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let remaining = if bounds.check.is_some() {
            Some(remaining.map_or(LOCK_RETRY, |time| time.min(LOCK_RETRY)))
        } else {
            remaining
        };
        let event = match process.poll_interval(remaining) {
            Some(wait) => received.recv_timeout(wait).ok(),
            None => received.recv().ok(),
        };
        match event {
            #[cfg(unix)]
            Some(Event::Exited) => exited = true,
            Some(Event::Stdout(bytes)) => stdout = Some(bytes?),
            Some(Event::Stderr(bytes)) => stderr = Some(bytes?),
            Some(Event::Written(result)) => written = Some(result),
            Some(Event::Stop(stopped)) => return Err(stopped.into()),
            None => {}
        }
        #[cfg(windows)]
        if !exited {
            exited = process.exited()?;
        }
    }
}

/// Moves one end of a pipe to a thread of its own, so that neither side of the
/// command ever waits for the other.
fn on_thread(work: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new()
        .name("setup-command-io".into())
        .spawn(work)
        .map(drop)
}

fn read_all(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes).map(|_| bytes)
}

fn read_bounded(mut pipe: impl Read, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; max_bytes];
    let mut len = 0;
    while len < max_bytes {
        let count = pipe.read(&mut bytes[len..])?;
        if count == 0 {
            break;
        }
        len += count;
    }
    if len == max_bytes && pipe.read(&mut [0])? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "command output exceeds its byte limit",
        ));
    }
    bytes.truncate(len);
    Ok(bytes)
}

struct Process {
    #[cfg(unix)]
    child: std::process::Child,
    #[cfg(windows)]
    child: crate::native_process::Child,
}

impl Process {
    fn attach(
        &mut self,
        events: &mpsc::Sender<Event>,
        input: Option<&[u8]>,
        max_bytes: Option<usize>,
    ) -> io::Result<()> {
        #[cfg(unix)]
        self.watch_exit(events.clone())?;
        let stdout = self.child.stdout.take().expect("piped stdout");
        let sender = events.clone();
        on_thread(move || {
            let bytes = match max_bytes {
                Some(limit) => read_bounded(stdout, limit),
                None => read_all(stdout),
            };
            drop(sender.send(Event::Stdout(bytes)));
        })?;
        if let Some(stderr) = self.child.stderr.take() {
            let sender = events.clone();
            on_thread(move || drop(sender.send(Event::Stderr(read_all(stderr)))))?;
        }
        if let Some(input) = input {
            let mut stdin = self.child.stdin.take().expect("piped stdin");
            let input = input.to_vec();
            let sender = events.clone();
            on_thread(move || {
                let written = stdin.write_all(&input);
                drop(stdin);
                let _ = sender.send(Event::Written(written));
            })?;
        }
        Ok(())
    }

    fn reap(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }
}

#[cfg(unix)]
impl Process {
    /// The command leads a process group, so a signal reaches everything it
    /// started that didn't move to another group.
    fn spawn(command: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        Ok(Self {
            child: command.process_group(0).spawn()?,
        })
    }

    /// An exit is an event, so nothing has to be polled.
    fn poll_interval(&self, remaining: Option<Duration>) -> Option<Duration> {
        remaining
    }

    /// Reports the exit but leaves the process unreaped. Until it is reaped,
    /// the system can't give its number to another process group, so a signal
    /// to the group can't reach a stranger.
    fn watch_exit(&self, events: mpsc::Sender<Event>) -> io::Result<()> {
        let pid = self.child.id();
        on_thread(move || {
            wait_unreaped(pid);
            let _ = events.send(Event::Exited);
        })
    }

    fn signal(&self, signal: libc::c_int) -> io::Result<()> {
        // SAFETY: sends a signal to the group led by our own child.
        if unsafe { libc::kill(-(self.child.id() as libc::pid_t), signal) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Ends the command and everything it started, and returns once they are
    /// gone. A runner that isn't root can't signal a tool it started through
    /// sudo. It then waits for that tool to end by itself, because the tool
    /// may still be changing the checkout.
    fn end(&mut self, received: &mpsc::Receiver<Event>) {
        if self.signal(libc::SIGTERM).is_ok() {
            let deadline = Instant::now() + TERMINATE_GRACE;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match received.recv_timeout(remaining) {
                    Ok(Event::Exited) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
        // Descendants that ignored SIGTERM can outlive the process that
        // started them, so this follows even after a clean exit.
        let _ = self.signal(libc::SIGKILL);
        let _ = self.child.wait();
        let deadline = Instant::now() + DESCENDANTS_GRACE;
        loop {
            match self.signal(0) {
                Err(error) if error.raw_os_error() == Some(libc::EPERM) => {}
                Err(_) => return,
                Ok(()) if Instant::now() >= deadline => {
                    tracing::warn!(
                        group = self.child.id(),
                        "killed preparation processes are still listed"
                    );
                    return;
                }
                Ok(()) => {
                    let _ = self.signal(libc::SIGKILL);
                }
            }
            std::thread::park_timeout(Duration::from_millis(2));
        }
    }
}

#[cfg(unix)]
fn wait_unreaped(pid: u32) {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid output buffer, and WNOWAIT leaves the
        // child for its owner to reap.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

#[cfg(windows)]
impl Process {
    /// The command and everything it starts belong to one Job Object, which
    /// ends them together.
    fn spawn(command: &mut Command) -> io::Result<Self> {
        Ok(Self {
            child: crate::native_process::Child::spawn(command)?,
        })
    }

    fn poll_interval(&self, remaining: Option<Duration>) -> Option<Duration> {
        let poll = Duration::from_millis(10);
        Some(remaining.map_or(poll, |remaining| remaining.min(poll)))
    }

    fn exited(&mut self) -> io::Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }

    fn end(&mut self, _received: &mpsc::Receiver<Event>) {
        // Terminate the whole job, and wait only on the leader's process handle,
        // not on EOF from pipes a descendant may have inherited.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(all(test, unix))]
#[path = "setup_control_tests.rs"]
mod tests;
