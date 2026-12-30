//! The operator's build disk probe: `motor-macvm build-disk-probe <sealed-image>
//! <work-directory>`, run on the macOS VM host without an installed runner.
//!
//! For each way of attaching the build disk (virtio block, then USB mass
//! storage) it boots two job VMs one after the other, each from a fresh APFS
//! clone of the sealed image, through the same job helper the runner starts.
//! The image's own guest agent finds the blank build disk in the first VM,
//! formats and mounts it at `BUILD_MOUNT` and runs a command that prints the
//! mount line, builds a small Cargo package and writes a marker file through
//! the checkout's `target` link. The second VM gets the first one's disk,
//! exactly as the runner hands a checkout's kept disk to its next job; its
//! agent mounts the existing volume (or prints why it could not and
//! reformats) and the command prints the mount line, builds again and reads
//! the marker.
//!
//! Each VM is set up as the runner sets up a job: the workspace and cargo-home
//! shares, a checkout whose directories have mode 0700 and whose `target` is
//! the runner's link to `BUILD_MOUNT`, the same Hello, command and output
//! exchange, and a returned file under `target/` in the boot configuration, so
//! the agent copies it out of the volume. The agent runs the command as the
//! job account with the image's shell and `CARGO_TARGET_DIR`, as for every
//! job. Both commands write a file into the checkout root, pause 3 s, build,
//! then wait 11 s, and check after each step that `target/` and
//! `CARGO_TARGET_DIR` still reach the build volume. After each VM stops, the
//! probe lists the agent's returns directory in the cargo-home share, which
//! must hold only the returned file, and reads the checkout's `target` link.
//! The runner's other host steps are not reproduced: the Git checkout,
//! sealing source files read-only, source modification times, the caller's
//! environment and the pause before the command is sent while the runner
//! admits the job.
//!
//! `--verify-tools PATH` also verifies the installed toolchain as the job
//! account in the first USB VM, using a trusted parity.py staged from PATH.
//!
//! `--graphics --boots N` observes N USB-equipped VMs with graphics.
//! `--neighbour-build --neighbour-source PATH --neighbour-cargo-home PATH`
//! first starts a second graphics VM, with its own blank USB disk, staged
//! Motor checkout and offline dependency cache. It rebuilds `motor-runner`
//! in release mode while the probe boots run in sequence. Loss in either VM
//! ends the batch after the observation in flight. The host then cancels the
//! neighbour's job if still running, waits for the agent's release report and
//! stops its VM. Its `RESULT neighbour:` line can be matched with the guest's
//! unified log on `neighbour/disk.img`, which build-disk-probe.sh keeps only
//! when `MOTOR_PROBE_KEEP=1` is set (the loss-probe wrapper sets it).
//!
//! Everything lives under the work directory, which must not exist yet. The
//! sealed image is only cloned, never written, and no runner state is read or
//! changed. Each build disk is a sparse file of `BUILD_DISK_SIZE`: the agent
//! recognizes the build disk by that exact size.
use crate::{
    BUILD_DISK, BUILD_DISK_BUS, BuildConfig, CARGO_HOME, DiskBus, JobVmConfig, JobVmRequest,
    SessionAcceptor, ShareLocation,
};
use motor_winagent::{Command, Frame, Peer, Profile, Protocol, Stream};
use std::io::{self, BufRead, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

mod graphics;
pub mod metal;
mod neighbour;
mod tools;

/// Where the probe's checkout appears in the guest. The agent only accepts
/// workspaces below /Users.
pub const CHECKOUT: &str = "/Users/motor-probe/checkout";

/// Prints the line `mount` shows for the build mount (`BUILD_MOUNT`), what
/// `diskutil` says about the volume's device (internal or removable,
/// encrypted or not), the checkout's `target` link and `CARGO_TARGET_DIR`. It
/// also defines `check`, which prints whether `target/` (followed through its
/// link) and `CARGO_TARGET_DIR` still reach the build volume at a named step:
/// the same directory, on another device than the checkout. When the volume
/// was mounted over the shared `target/` directory, the path stopped reaching
/// it about 3.5 seconds after mounting.
const DESCRIBE: &str = r#"line=$(mount | grep -F " on /private/var/motor/build (" || true)
echo "mount: ${line:-nothing is mounted at /private/var/motor/build}"
device=${line%% on *}
if [ -n "$line" ]; then
  /usr/sbin/diskutil info "$device" | grep -E 'Protocol|Device Location|Removable Media|Encrypted|FileVault|Locked' | sed 's/^ */diskutil: /'
fi
echo "target: $(readlink target 2>&1)"
echo "cargo-target-dir: ${CARGO_TARGET_DIR:-unset}"
check() {
  here=$(stat -f %d .)
  there=$(stat -L -f %d:%i target 2>/dev/null) || there=missing
  mount=$(stat -L -f %d:%i "${CARGO_TARGET_DIR:-/nonexistent}" 2>/dev/null) || mount=missing
  if [ "$there" != missing ] && [ "$there" = "$mount" ] && [ "${there%%:*}" != "$here" ]; then
    echo "check $1: volume"
  else
    echo "check $1: share (target $there, CARGO_TARGET_DIR $mount, checkout dev $here)"
  fi
}
check start
"#;

/// What the runner's end-to-end job does around `target/`: a file written
/// into the checkout root (that job sends Cargo's log there), a pause of a
/// few seconds, a Cargo build, then a wait of more than 10 seconds, which
/// is longer than the mount over the share used to last, checking `target/`
/// after each step.
const BUILD: &str = r#": > probe-root-write
check after-root-write
sleep 3
check after-sleep
cargo build --offline 2>build.log
echo "cargo: exit $?"
check after-cargo
sleep 11
check after-long-wait
"#;

/// The probe checkout's Cargo package, built by both VMs.
const CARGO_TOML: &str =
    "[package]\nname = \"buildcheck\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
const CARGO_LOCK: &str = "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"buildcheck\"\nversion = \"0.1.0\"\n";
const MAIN_RS: &str = "fn main() {\n    println!(\"build disk check\");\n}\n";

/// The returned file each VM's agent copies out of the build volume into
/// `TARGET_RETURNS` in the cargo-home share, relative to `target/`, as for a
/// runner job with a return path there.
pub const RETURNED: &str = "debug/buildcheck";
const RETURN_MAX_BYTES: u64 = 64 << 20;

/// The first VM's command: describe the volume, build, then write the marker.
pub fn first_command(marker: &str) -> String {
    format!(
        "{DESCRIBE}{BUILD}printf '%s\\n' '{marker}' > target/probe-marker\necho \"wrote: $(cat target/probe-marker)\"\ncheck end\n"
    )
}

/// The second VM's command: describe the volume, build, then read the marker.
pub fn second_command() -> String {
    format!("{DESCRIBE}{BUILD}echo \"read: $(cat target/probe-marker 2>&1)\"\ncheck end\n")
}

/// What one probe VM reported.
#[derive(Debug, Default)]
pub struct Run {
    pub stdout: String,
    pub stderr: String,
    /// The agent's Exit or Signal; `None` when the session ended without one.
    pub terminal: Option<Frame>,
    /// What the agent's `BuildRelease` said; `None` when it sent none.
    pub released: Option<bool>,
    /// Why the session failed, if it did.
    pub failure: Option<String>,
    /// What the host found in the agent's returns directory in the
    /// cargo-home share once the VM stopped, relative to it, sorted:
    /// directories end with `/`, links are shown with their target. Only the
    /// returned file belongs there.
    pub returns: Vec<String>,
    /// The checkout's `target` link once the VM stopped, as read on the host.
    pub target_link: Option<String>,
}

/// Whether the second VM mounted the volume the first one formatted, with
/// `target/` reaching the volume at every step of both commands and the
/// shared `target/` holding only the returned file. Returns the reason when
/// it did not.
pub fn verdict(marker: &str, first: &Run, second: &Run) -> Result<(), String> {
    let clean = |run: &Run, which: &str| -> Result<(), String> {
        if let Some(failure) = &run.failure {
            return Err(format!("{which} VM: {failure}"));
        }
        if let Some(line) = run
            .stderr
            .lines()
            .find(|line| line.contains("build disk could not be released"))
        {
            return Err(format!("{which} VM: {line}"));
        }
        if run.terminal != Some(Frame::exit(0)) {
            return Err(format!("{which} VM ended with {:?}", run.terminal));
        }
        if run.released != Some(true) {
            return Err(format!(
                "{which} VM: the agent reported the build disk released: {:?}",
                run.released
            ));
        }
        if let Some(line) = run
            .stdout
            .lines()
            .find(|line| line.starts_with("check ") && !line.ends_with(": volume"))
        {
            return Err(format!("{which} VM: target/ left the build volume: {line}"));
        }
        if !run.stdout.contains("check end: volume") {
            return Err(format!("{which} VM did not finish its checks"));
        }
        if !run.stdout.contains("cargo: exit 0") {
            return Err(format!("{which} VM: the Cargo build failed"));
        }
        if run.target_link.as_deref() != Some(crate::BUILD_MOUNT) {
            return Err(format!(
                "{which} VM: the checkout's target is {:?}, not the link to {}",
                run.target_link,
                crate::BUILD_MOUNT
            ));
        }
        let expected = ["debug/".to_owned(), RETURNED.to_owned()];
        if run.returns != expected {
            return Err(format!(
                "{which} VM: the returns directory holds {:?}, not just the returned file",
                run.returns
            ));
        }
        Ok(())
    };
    clean(first, "first")?;
    if !first.stdout.contains(&format!("wrote: {marker}")) {
        return Err("first VM did not write the marker".into());
    }
    clean(second, "second")?;
    if let Some(line) = second
        .stderr
        .lines()
        .find(|line| line.contains("build disk could not be used"))
    {
        return Err(format!("second VM reformatted the disk: {line}"));
    }
    if !second.stdout.contains(&format!("read: {marker}")) {
        return Err("second VM did not read the first VM's marker".into());
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn random_hex(bytes: usize) -> io::Result<String> {
    let mut random = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(random.iter().map(|b| format!("{b:02x}")).collect())
}

/// Runs the probe. Returns an error when the production attachment
/// (`BUILD_DISK_BUS`) did not let the second VM mount the first VM's volume,
/// or when requested toolchain verification did not pass.
pub fn run(image: &Path, work: &Path, options: &[&str]) -> io::Result<()> {
    let parity = tools::option_path(options)?.map(tools::load).transpose()?;
    if !work.is_absolute() || !image.is_absolute() {
        return Err(invalid(
            "the image and work directory must be absolute paths",
        ));
    }
    std::fs::DirBuilder::new().mode(0o700).create(work)?;
    let helper = std::env::current_exe()?;
    let mut production = Err(invalid("the production attachment was not probed"));
    let mut verified_tools = Ok(());
    for bus in [DiskBus::Virtio, DiskBus::Usb] {
        println!("== build disk attached as {} ==", bus.name());
        let directory = work.join(bus.name());
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let marker = format!("motor-probe-{}", random_hex(8)?);
        let attachment = Attachment::Reuse {
            bus,
            disk: None,
            parity: parity.as_deref(),
        };
        let first = boot(
            &helper,
            image,
            &directory,
            "first",
            attachment,
            &first_command(&marker),
        );
        let disk = directory.join("first").join(BUILD_DISK);
        let second = if first.failure.is_none() {
            boot(
                &helper,
                image,
                &directory,
                "second",
                Attachment::Reuse {
                    bus,
                    disk: Some(&disk),
                    parity: None,
                },
                &second_command(),
            )
        } else {
            Run {
                failure: Some("not started: the first VM failed".into()),
                ..Run::default()
            }
        };
        let result = verdict(&marker, &first, &second);
        match &result {
            Ok(()) => println!(
                "RESULT {}: the second VM mounted the first VM's volume",
                bus.name()
            ),
            Err(reason) => println!("RESULT {}: not reused: {reason}", bus.name()),
        }
        if bus == BUILD_DISK_BUS {
            production = result.map_err(invalid);
        }
        if attachment.parity().is_some() {
            verified_tools = tools::verdict(&first);
            match &verified_tools {
                Ok(()) => println!("RESULT tools: {}", tools::VERIFIED),
                Err(error) => println!("RESULT tools: not verified: {error}"),
            }
        }
    }
    production.and(verified_tools)
}

/// Inputs for the neighbour's offline Cargo build, copied into its shares.
pub struct NeighbourInputs<'a> {
    pub source: &'a Path,
    pub cargo_home: &'a Path,
}

/// Observes fresh graphics VMs with the runner's USB attachment, optionally
/// alongside one persistent build VM.
pub fn run_graphics(
    image: &Path,
    work: &Path,
    boots: std::num::NonZeroUsize,
    inputs: Option<NeighbourInputs<'_>>,
) -> io::Result<()> {
    if !work.is_absolute() || !image.is_absolute() {
        return Err(invalid(
            "the image and work directory must be absolute paths",
        ));
    }
    std::fs::DirBuilder::new().mode(0o700).create(work)?;
    let helper = std::env::current_exe()?;
    let command = graphics::command();
    let Some(inputs) = inputs else {
        return observe_graphics(&helper, image, work, boots, &command, || true, false);
    };
    neighbour::stage(
        &work.join("neighbour-checkout"),
        &work.join("neighbour-cargo-home"),
        inputs,
    )?;
    std::thread::scope(|scope| {
        use neighbour::Event;
        let (tx, rx) = mpsc::channel();
        let helper = &helper;
        let worker = scope.spawn(move || {
            boot(
                helper,
                image,
                work,
                neighbour::NAME,
                Attachment::Neighbour(&tx),
                &graphics::neighbour_command(),
            )
        });
        let mut loss_in_neighbour = false;
        let (mut session, observations) = match rx.recv_timeout(Duration::from_secs(600)) {
            Ok(Event::Ready(session)) => {
                let observations = observe_graphics(
                    helper,
                    image,
                    work,
                    boots,
                    &command,
                    || {
                        loss_in_neighbour |= matches!(rx.try_recv(), Ok(Event::Lost));
                        !loss_in_neighbour && !worker.is_finished()
                    },
                    true,
                );
                (Some(session), observations)
            }
            Ok(Event::Lost) | Err(_) => {
                (None, Err(invalid("neighbour did not start a Cargo build")))
            }
        };
        loss_in_neighbour |= matches!(rx.try_recv(), Ok(Event::Lost));
        drop(rx);
        let cancelled = if !loss_in_neighbour && !worker.is_finished() {
            session
                .as_mut()
                .is_some_and(|session| match neighbour::cancel(session) {
                    Ok(()) => true,
                    Err(error) => {
                        println!("neighbour: could not cancel the guest build: {error}");
                        false
                    }
                })
        } else {
            false
        };
        let run = worker
            .join()
            .map_err(|_| invalid("neighbour thread panicked"))?;
        let summary = graphics::Summary::parse(&run.stdout).with_watch(&run.stderr);
        let complete = run.failure.is_none()
            && run.released == Some(true)
            && (summary.lost()
                || (cancelled
                    && run.terminal
                        == Some(Frame::Signal {
                            signal: libc::SIGKILL,
                        })));
        println!("{}", summary.neighbour_line(complete));
        if !complete {
            return Err(invalid("the neighbour observation failed"));
        }
        observations
    })
}

fn observe_graphics(
    helper: &Path,
    image: &Path,
    work: &Path,
    boots: std::num::NonZeroUsize,
    command: &str,
    mut can_start: impl FnMut() -> bool,
    stop_on_loss: bool,
) -> io::Result<()> {
    let mut failed = false;
    for index in 1..=boots.get() {
        if !can_start() {
            break;
        }
        let name = format!("boot-{index}");
        let run = boot(helper, image, work, &name, Attachment::Graphics, command);
        let complete = run.failure.is_none() && run.terminal == Some(Frame::exit(0));
        failed |= !complete;
        let mut summary = graphics::Summary::parse(&run.stdout);
        if stop_on_loss {
            summary = summary.with_watch(&run.stderr);
        }
        println!(
            "RESULT graphics {name}: {}",
            summary.graphics_line(complete)
        );
        if stop_on_loss && summary.lost() {
            break;
        }
    }
    if failed {
        return Err(invalid("one or more graphics observations failed"));
    }
    Ok(())
}

/// Reconstructs the graphics probe's plan in the job helper process. Every
/// job VM has a display, so this is the production plan.
pub fn graphics_plan(request: JobVmRequest) -> io::Result<JobVmConfig> {
    JobVmConfig::new(request)
}

#[derive(Clone, Copy)]
enum Attachment<'a> {
    Reuse {
        bus: DiskBus,
        disk: Option<&'a Path>,
        parity: Option<&'a [u8]>,
    },
    Graphics,
    Neighbour(&'a mpsc::Sender<neighbour::Event>),
}

impl<'a> Attachment<'a> {
    fn parity(self) -> Option<&'a [u8]> {
        match self {
            Self::Reuse {
                bus: DiskBus::Usb,
                disk: None,
                parity,
            } => parity,
            _ => None,
        }
    }

    fn log_prefix(self) -> &'static str {
        match self {
            Self::Neighbour(_) => "neighbour: ",
            _ => "",
        }
    }
}

/// Boots one job VM through the job helper and runs `command` in it. Never
/// fails outright: every problem is recorded in the returned `Run`.
fn boot(
    helper: &Path,
    image: &Path,
    directory: &Path,
    name: &str,
    attachment: Attachment<'_>,
    command: &str,
) -> Run {
    println!("-- {name} VM --");
    let label = attachment.log_prefix();
    let mut run = Run::default();
    if let Err(error) = boot_with(
        helper, image, directory, name, attachment, command, &mut run,
    ) {
        run.failure = Some(error.to_string());
    }
    match &run.failure {
        Some(failure) => println!("{label}{name} VM failed: {failure}"),
        None => println!("{label}{name} VM ended with {:?}", run.terminal),
    }
    run
}

fn boot_with(
    helper: &Path,
    image: &Path,
    directory: &Path,
    name: &str,
    attachment: Attachment<'_>,
    command: &str,
    run: &mut Run,
) -> io::Result<()> {
    let label = attachment.log_prefix();
    let plan = if matches!(attachment, Attachment::Neighbour(_)) {
        prepare_job_with(image, directory, name, true)?
    } else {
        prepare_job(image, directory, name)?
    };
    let (plan, build) = match attachment {
        Attachment::Reuse { bus, disk, .. } => {
            if let Some(disk) = disk {
                // As the runner does with a kept disk: replace the blank one.
                std::fs::rename(disk, plan.request().clone.join(BUILD_DISK))?;
            }
            // A runner job with a return path under target/ asks the agent for it.
            let build = BuildConfig {
                returns: vec![RETURNED.into()],
                return_max_bytes: RETURN_MAX_BYTES,
            };
            (plan.with_build_disk_bus(bus), build)
        }
        Attachment::Graphics | Attachment::Neighbour(_) => (plan, BuildConfig::default()),
    };
    let request = plan.request();
    let verified_command;
    let command = if let Some(parity) = attachment.parity() {
        tools::stage(&request.workspace.host, parity)?;
        verified_command = tools::command_after(command);
        &verified_command
    } else {
        command
    };
    let nonce = random_hex(16)?;
    crate::create_job_nonce_disk(&request.nonce_disk, &nonce, &plan.mounts(), &build)?;
    let slot = std::fs::File::create(directory.join(format!("{name}.slot")))?;
    let mut job = match attachment {
        Attachment::Reuse { .. } => crate::spawn_job_helper(helper, &plan, &slot)?,
        Attachment::Graphics | Attachment::Neighbour(_) => {
            crate::spawn_helper(helper, &["build-disk-probe-graphics-job"], &plan, &slot)?
        }
    };
    let reports = std::fs::File::from(job.reports.as_fd().try_clone_to_owned()?);
    let printer = std::thread::spawn(move || {
        for line in io::BufReader::new(reports).lines().map_while(Result::ok) {
            println!("{label}helper: {line}");
        }
    });
    job.open_gate()?;
    let result = match attachment {
        Attachment::Neighbour(tx) => converse_with(
            &mut job.session,
            &nonce,
            &request.clone,
            command,
            run,
            true,
            Some(tx),
        ),
        _ => converse(&mut job.session, &nonce, &request.clone, command, run, true),
    };
    // Closing the gate stops the VM; the helper exits once it has stopped.
    job.close_gate();
    let status = job.child.wait()?;
    let _ = printer.join();
    if !status.success() {
        println!("{label}helper exited with {status}");
        if matches!(attachment, Attachment::Neighbour(_)) {
            result?;
            return Err(invalid(format!("neighbour helper exited with {status}")));
        }
    }
    // Only the reuse probe requests a returned build artifact.
    if matches!(attachment, Attachment::Reuse { .. }) {
        match list(&request.cargo_home.host.join(crate::TARGET_RETURNS)) {
            Ok(entries) => run.returns = entries,
            Err(error) => println!("returns: unreadable: {error}"),
        }
        for entry in &run.returns {
            println!("returns: {entry}");
        }
    }
    // The checkout's target should still be the link after the VM has stopped.
    run.target_link = std::fs::read_link(request.workspace.host.join("target"))
        .ok()
        .map(|link| link.to_string_lossy().into_owned());
    println!("{label}target link: {:?}", run.target_link);
    result
}

fn prepare_job(image: &Path, directory: &Path, name: &str) -> io::Result<JobVmConfig> {
    prepare_job_with(image, directory, name, false)
}

fn prepare_job_with(
    image: &Path,
    directory: &Path,
    name: &str,
    staged: bool,
) -> io::Result<JobVmConfig> {
    let clone = directory.join(name);
    crate::clone_image(image, &clone)?;
    let workspace = directory.join(format!("{name}-checkout"));
    let cargo_home = directory.join(format!("{name}-cargo-home"));
    if !staged {
        write_checkout(&workspace)?;
        std::fs::DirBuilder::new().mode(0o700).create(&cargo_home)?;
    }
    JobVmConfig::new(JobVmRequest {
        clone,
        nonce_disk: directory.join(format!("{name}.nonce")),
        workspace: ShareLocation {
            host: workspace,
            tag: "workspace".into(),
            guest: CHECKOUT.into(),
        },
        siblings: Vec::new(),
        cargo_home: ShareLocation {
            host: cargo_home,
            tag: "cargo-home".into(),
            guest: CARGO_HOME.into(),
        },
    })
}

/// Writes the probe's Cargo checkout, with directories created as the runner
/// creates its staged ones (mode 0700) and `target` the runner's link to the
/// guest's build mount.
fn write_checkout(workspace: &Path) -> io::Result<()> {
    for directory in [workspace.to_owned(), workspace.join("src")] {
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
    }
    std::os::unix::fs::symlink(crate::BUILD_MOUNT, workspace.join("target"))?;
    std::fs::write(workspace.join("Cargo.toml"), CARGO_TOML)?;
    std::fs::write(workspace.join("Cargo.lock"), CARGO_LOCK)?;
    std::fs::write(workspace.join("src/main.rs"), MAIN_RS)?;
    std::fs::write(workspace.join(".gitignore"), "target/\n")
}

/// Everything below `root`, relative to it and sorted, without following
/// links: directories end with `/` and links show their target.
pub fn list(root: &Path) -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory)? {
            let path = entry?.path();
            let relative = path
                .strip_prefix(root)
                .map_err(|error| invalid(error.to_string()))?
                .to_string_lossy()
                .into_owned();
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.is_symlink() {
                found.push(format!(
                    "{relative} -> {}",
                    std::fs::read_link(&path)?.display()
                ));
            } else if metadata.is_dir() {
                found.push(format!("{relative}/"));
                pending.push(path);
            } else {
                found.push(relative);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// The runner's side of one job session: authenticate the agent's Hello, send
/// the command and collect its output until Exit, Signal or the session's end.
fn converse(
    session: &mut std::os::unix::net::UnixStream,
    nonce: &str,
    clone: &Path,
    command: &str,
    run: &mut Run,
    show_stdout: bool,
) -> io::Result<()> {
    converse_with(session, nonce, clone, command, run, show_stdout, None)
}

fn converse_with(
    session: &mut std::os::unix::net::UnixStream,
    nonce: &str,
    clone: &Path,
    command: &str,
    run: &mut Run,
    show_stdout: bool,
    neighbour: Option<&mpsc::Sender<neighbour::Event>>,
) -> io::Result<()> {
    let mut acceptor = SessionAcceptor::new(nonce.into(), clone.display().to_string())?;
    acceptor.claim()?;
    let mut protocol = Protocol::with_profile(Profile::Macos, nonce)?;
    // Booting a fresh clone takes a while. The neighbour sends periodic
    // heartbeats so an idle timeout does not cut short a long compilation.
    session.set_read_timeout(Some(Duration::from_secs(600)))?;
    let mut input = io::BufReader::new(session.try_clone()?);
    let hello = motor_winagent::read_frame(&mut input)?
        .ok_or_else(|| invalid("the session closed before the agent's Hello"))?;
    acceptor.authenticate(&hello)?;
    protocol.accept(Peer::Agent, &hello)?;
    let tree_end = Frame::TreeEnd {
        command: Command {
            command: command.into(),
            cwd: CHECKOUT.into(),
            workspace: CHECKOUT.into(),
            source_commit: "0".repeat(40),
            env: Default::default(),
        },
    };
    protocol.accept(Peer::Host, &tree_end)?;
    motor_winagent::write_frame(session, &tree_end)?;
    let label = if neighbour.is_some() {
        "neighbour: "
    } else {
        ""
    };
    let mut watch = neighbour::OutputWatch::default();
    loop {
        let Some(frame) = motor_winagent::read_frame(&mut input)? else {
            return Err(invalid(
                "the agent closed the session without Exit or Signal",
            ));
        };
        protocol.accept(Peer::Agent, &frame)?;
        match frame {
            Frame::Started {} => println!("{label}agent: started"),
            Frame::Output { stream, bytes } => {
                let text = String::from_utf8_lossy(&bytes);
                let (prefix, collected) = match stream {
                    Stream::Stdout => ("stdout", &mut run.stdout),
                    Stream::Stderr => ("stderr", &mut run.stderr),
                };
                if show_stdout || stream != Stream::Stdout {
                    for line in text.lines() {
                        println!("{label}{prefix}: {line}");
                    }
                }
                collected.push_str(&text);
                if let (Stream::Stdout, Some(tx)) = (stream, neighbour) {
                    watch.observe(collected, session, tx)?;
                }
            }
            Frame::BuildRelease { released, reason } => {
                println!("{label}agent: build disk released: {released} {reason:?}");
                run.released = Some(released);
            }
            terminal @ (Frame::Exit { .. } | Frame::Signal { .. }) => {
                run.terminal = Some(terminal);
                return Ok(());
            }
            other => return Err(invalid(format!("unexpected agent frame {other:?}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clean exit whose checks all found the volume, whose build succeeded
    /// and whose shared target/ holds only the returned file.
    fn exited(stdout: &str, stderr: &str) -> Run {
        Run {
            stdout: format!("check start: volume\ncargo: exit 0\n{stdout}check end: volume\n"),
            stderr: stderr.into(),
            terminal: Some(Frame::exit(0)),
            released: Some(true),
            failure: None,
            returns: vec!["debug/".into(), RETURNED.into()],
            target_link: Some(crate::BUILD_MOUNT.into()),
        }
    }

    #[test]
    fn reuse_needs_both_clean_exits_the_marker_and_no_reformat() {
        let first = exited("mount: x\nwrote: m1\n", "");
        assert_eq!(verdict("m1", &first, &exited("read: m1\n", "")), Ok(()));
        let reformatted = exited(
            "read: m1\n",
            "motor: the build disk could not be used (mount_apfs failed); it was reformatted, so this build starts cold\n",
        );
        assert!(
            verdict("m1", &first, &reformatted)
                .unwrap_err()
                .contains("reformatted")
        );
        let missing = exited(
            "read: cat: target/probe-marker: No such file or directory\n",
            "",
        );
        assert!(verdict("m1", &first, &missing).is_err());
        let closed = Run {
            failure: Some("the agent closed the session without Exit or Signal".into()),
            ..exited("read: m1\n", "")
        };
        assert!(
            verdict("m1", &first, &closed)
                .unwrap_err()
                .contains("second VM")
        );
        let failed_first = Run {
            terminal: Some(Frame::exit(1)),
            ..exited("wrote: m1\n", "")
        };
        assert!(verdict("m1", &failed_first, &exited("read: m1\n", "")).is_err());
    }

    /// The failing runner job's signs: target/ leaving the build volume at
    /// some step, the agent's release failure, anything but the returned file
    /// in the returns directory, and the checkout's target link replaced.
    #[test]
    fn target_leaving_the_volume_fails_the_probe_and_names_the_step() {
        let second = exited("read: m1\n", "");
        let left = exited(
            "wrote: m1\ncheck after-long-wait: share (target 889192450:2, CARGO_TARGET_DIR 16777244:2, checkout dev 889192450)\n",
            "",
        );
        let error = verdict("m1", &left, &second).unwrap_err();
        assert!(error.contains("check after-long-wait: share"), "{error}");
        let unreleased = exited(
            "wrote: m1\n",
            "motor: the build disk could not be released: the build mount no longer names the build volume's root\n",
        );
        let error = verdict("m1", &unreleased, &second).unwrap_err();
        assert!(error.contains("could not be released"), "{error}");
        let written = Run {
            returns: vec!["CACHEDIR.TAG".into(), "debug/".into(), RETURNED.into()],
            ..exited("wrote: m1\n", "")
        };
        let error = verdict("m1", &written, &second).unwrap_err();
        assert!(error.contains("CACHEDIR.TAG"), "{error}");
        let replaced = Run {
            target_link: None,
            ..exited("wrote: m1\n", "")
        };
        let error = verdict("m1", &replaced, &second).unwrap_err();
        assert!(error.contains("not the link"), "{error}");
        for released in [None, Some(false)] {
            let unreported = Run {
                released,
                ..exited("wrote: m1\n", "")
            };
            let error = verdict("m1", &unreported, &second).unwrap_err();
            assert!(error.contains("build disk released"), "{error}");
        }
        let unbuilt = Run {
            stdout: "check start: volume\ncargo: exit 101\nwrote: m1\ncheck end: volume\n".into(),
            ..exited("", "")
        };
        assert!(
            verdict("m1", &unbuilt, &second)
                .unwrap_err()
                .contains("Cargo")
        );
    }

    #[test]
    fn returns_are_listed_without_following_links() {
        let scratch = cortexkit_test_support::ScratchDir::new("probe-list");
        let root = scratch.join("returns");
        std::fs::create_dir_all(root.join("debug")).unwrap();
        std::fs::write(root.join("debug/buildcheck"), "x").unwrap();
        std::os::unix::fs::symlink("/", root.join("escape")).unwrap();
        assert_eq!(
            list(&root).unwrap(),
            ["debug/", "debug/buildcheck", "escape -> /"]
        );
    }

    /// Both commands check target/ around a root write, a 3 s pause, a Cargo
    /// build and a wait of more than 10 s, and are valid shell.
    #[test]
    fn commands_check_the_build_mount_over_more_than_ten_seconds() {
        let first = first_command("m1");
        assert!(first.contains(&format!("mount | grep -F \" on {} (\"", crate::BUILD_MOUNT)));
        assert!(first.contains("'m1' > target/probe-marker"));
        assert!(second_command().contains("read: $(cat target/probe-marker"));
        for command in [&first, &second_command()] {
            for step in [
                "check start",
                ": > probe-root-write\ncheck after-root-write",
                "sleep 3\ncheck after-sleep",
                "cargo build --offline 2>build.log",
                "check after-cargo",
                "sleep 11\ncheck after-long-wait",
                "check end",
            ] {
                assert!(command.contains(step), "{step}");
            }
            assert!(
                std::process::Command::new("/bin/bash")
                    .args(["-n", "-c", command])
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }

    #[test]
    fn tools_option_is_standalone_and_selects_only_the_first_usb_guest() {
        assert_eq!(tools::option_path(&[]).unwrap(), None);
        assert_eq!(
            tools::option_path(&["--verify-tools", "path with spaces/parity.py"]).unwrap(),
            Some(Path::new("path with spaces/parity.py"))
        );
        for options in [
            &["--verify-tools"][..],
            &["--verify-tools", "--graphics"],
            &["--verify-tools", "parity.py", "--graphics", "--boots", "1"],
            &["--graphics", "--boots", "1", "--verify-tools", "parity.py"],
            &["--verify-tools", "parity.py", "--verify-tools", "parity.py"],
        ] {
            assert!(tools::option_path(options).is_err(), "{options:?}");
        }

        let parity = b"trusted parity module";
        for bus in [DiskBus::Virtio, DiskBus::Usb] {
            for disk in [None, Some(Path::new("kept.img"))] {
                let attachment = Attachment::Reuse {
                    bus,
                    disk,
                    parity: Some(parity),
                };
                assert_eq!(
                    attachment.parity().is_some(),
                    bus == DiskBus::Usb && disk.is_none()
                );
            }
        }
        assert!(Attachment::Graphics.parity().is_none());
        let (tx, _) = mpsc::channel();
        assert!(Attachment::Neighbour(&tx).parity().is_none());
    }

    #[test]
    fn tool_inventory_stages_a_copy_and_runs_after_the_unchanged_build_checks() {
        let scratch = cortexkit_test_support::ScratchDir::new("probe-parity");
        let workspace = scratch.join("checkout");
        write_checkout(&workspace).unwrap();
        let source = scratch.join("operator's parity copy.py");
        let bytes = b"# trusted inventory module\n";
        std::fs::write(&source, bytes).unwrap();
        assert!(tools::load(&workspace).is_err());
        tools::stage(&workspace, &tools::load(&source).unwrap()).unwrap();
        let staged = workspace.join("parity.py");
        assert!(std::fs::symlink_metadata(&staged).unwrap().is_file());
        assert_eq!(std::fs::read(&staged).unwrap(), bytes);
        assert!(tools::stage(&workspace, b"replacement").is_err());

        let build = first_command("m1");
        let command = tools::command_after(&build);
        // The account check comes before the inventory, both after the build.
        let checks = command.strip_prefix(build.as_str()).unwrap();
        assert!(checks.starts_with("ids=$(/bin/ps "));
        assert!(checks.contains("esac\n/usr/bin/python3 -B - "));
        assert!(!command.contains(source.to_str().unwrap()));
        assert!(command.contains("runpy.run_path(\"./parity.py\")"));
        assert!(
            std::process::Command::new("/bin/bash")
                .args(["-n", "-c", &command])
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn tools_requires_the_exact_marker_in_assembled_guest_stdout_and_a_clean_exit() {
        let (mut host, mut agent) = std::os::unix::net::UnixStream::pair().unwrap();
        let nonce = "a".repeat(32);
        let clone = Path::new("/first-usb-image");
        for frame in [
            Frame::Hello {
                version: Profile::Macos.version(),
                nonce: nonce.clone(),
            },
            Frame::Started {},
            Frame::Output {
                stream: Stream::Stdout,
                bytes: b"check end: volume\nverified: motorjob Go and ".to_vec(),
            },
            Frame::Output {
                stream: Stream::Stdout,
                bytes: b"Intel Rust\n".to_vec(),
            },
            Frame::BuildRelease {
                released: true,
                reason: String::new(),
            },
            Frame::exit(0),
        ] {
            motor_winagent::write_frame(&mut agent, &frame).unwrap();
        }
        let mut run = Run::default();
        let command = tools::command_after(&first_command("m1"));
        converse(&mut host, &nonce, clone, &command, &mut run, false).unwrap();
        let Some(Frame::TreeEnd { command: job }) = motor_winagent::read_frame(&mut agent).unwrap()
        else {
            panic!("expected a job command");
        };
        assert_eq!(job.command, command);
        assert_eq!(job.cwd, CHECKOUT);
        assert!(job.env.is_empty());
        tools::verdict(&run).unwrap();

        run.terminal = Some(Frame::exit(1));
        assert!(tools::verdict(&run).is_err());
        run.terminal = Some(Frame::exit(0));
        run.stdout = format!(
            "not {marker}\n{marker} (unconfirmed)\n",
            marker = tools::VERIFIED
        );
        run.stderr = format!("{}\n", tools::VERIFIED);
        assert!(tools::verdict(&run).is_err());
    }
}
