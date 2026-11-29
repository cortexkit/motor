//! Staging and live control for the graphics probe's offline build VM.

use super::{graphics, invalid};
use motor_winagent::Frame;
use std::io;
use std::os::unix::{fs::DirBuilderExt, net::UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;

pub(super) const NAME: &str = "neighbour";

pub(super) fn stage(
    workspace: &Path,
    cargo_home: &Path,
    inputs: super::NeighbourInputs<'_>,
) -> io::Result<()> {
    let source = inputs.source.canonicalize()?;
    let cache = inputs.cargo_home.canonicalize()?;
    for path in [workspace, cargo_home] {
        std::fs::DirBuilder::new().mode(0o700).create(path)?;
    }
    stage_source(&source, workspace)?;
    if !workspace.join("Cargo.lock").is_file()
        || !workspace.join("crates/motor-runner/Cargo.toml").is_file()
    {
        return Err(invalid(
            "--neighbour-source must name the Motor checkout root with Cargo.lock committed",
        ));
    }

    let mut found = false;
    for name in ["registry", "git"] {
        let path = cache.join(name);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
            Ok(metadata) if !metadata.is_dir() => {
                return Err(invalid(format!(
                    "{} must be a directory, not a symlink",
                    path.display()
                )));
            }
            Ok(_) => {}
        }
        found = true;
        // Do not follow links out of the explicitly selected cache directories.
        let status = Command::new("/bin/cp")
            .arg(if cfg!(target_os = "macos") {
                "-cRP"
            } else {
                "-RP"
            })
            .arg(&path)
            .arg(cargo_home)
            .status()?;
        if !status.success() {
            return Err(invalid(format!(
                "could not stage {}: {status}",
                path.display()
            )));
        }
    }
    if !found {
        return Err(invalid(
            "--neighbour-cargo-home has neither a registry/ nor a git/ directory",
        ));
    }

    let status = Command::new("cargo")
        .args([
            "fetch",
            "--locked",
            "--offline",
            "--target",
            "aarch64-apple-darwin",
        ])
        .current_dir(workspace)
        .env("CARGO_HOME", cargo_home)
        .status()
        .map_err(|e| {
            invalid(format!(
                "could not start the neighbour's offline Cargo preflight: {e}"
            ))
        })?;
    if !status.success() {
        return Err(invalid(format!(
            "neighbour offline Cargo preflight failed ({status}); supply a Cargo home with the Motor lockfile's macOS dependencies"
        )));
    }
    std::os::unix::fs::symlink(crate::BUILD_MOUNT, workspace.join("target"))
}

fn stage_source(source: &Path, workspace: &Path) -> io::Result<()> {
    let mut archive = Command::new("git")
        .args(["archive", "--format=tar", "HEAD"])
        .current_dir(source)
        .stdout(Stdio::piped())
        .spawn()?;
    let unpack = Command::new("/usr/bin/tar")
        .args(["-xf", "-", "--exclude", ".git", "--exclude", "target"])
        .current_dir(workspace)
        .stdin(archive.stdout.take().unwrap())
        .status();
    if !archive.wait()?.success() || !unpack?.success() {
        return Err(invalid(
            "could not stage tracked files from the neighbour's Motor checkout HEAD",
        ));
    }
    Ok(())
}

pub(super) enum Event {
    Ready(UnixStream),
    Lost,
}

/// Watch the neighbour while the host is busy with a graphics boot. Output
/// frames can split a sample, so only interpret complete lines here.
#[derive(Default)]
pub(super) struct OutputWatch {
    summary: graphics::Summary,
    consumed: usize,
    ready: bool,
}

impl OutputWatch {
    pub(super) fn observe(
        &mut self,
        stdout: &str,
        session: &UnixStream,
        tx: &Sender<Event>,
    ) -> io::Result<()> {
        let remaining = &stdout[self.consumed..];
        let Some(end) = remaining.rfind('\n') else {
            return Ok(());
        };
        for line in remaining[..=end].lines() {
            let was_lost = self.summary.lost();
            if self.summary.observe(line) && !self.ready {
                self.ready = true;
                tx.send(Event::Ready(session.try_clone()?))
                    .map_err(|_| invalid("host stopped waiting for the neighbour"))?;
            }
            if self.summary.lost() && !was_lost {
                let _ = tx.send(Event::Lost);
            }
        }
        self.consumed += end + 1;
        Ok(())
    }
}

pub(super) fn cancel(session: &mut UnixStream) -> io::Result<()> {
    // The agent kills the job account's workload, flushes its diagnostics, and
    // releases the build disk before sending the terminal status. Keep the
    // VM's helper gate open until the session has delivered that status.
    let result = motor_winagent::write_frame(session, &Frame::Cancel {});
    if result.is_err() {
        let _ = session.shutdown(std::net::Shutdown::Both);
    }
    result
}
