use super::{Run, invalid};
use motor_winagent::Frame;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

const STAGED: &str = "parity.py";
pub(super) const VERIFIED: &str = "verified: motorjob Go and Intel Rust";

pub(super) fn option_path<'a>(options: &[&'a str]) -> io::Result<Option<&'a Path>> {
    match options {
        [] => Ok(None),
        ["--verify-tools", path] if !path.is_empty() && !path.starts_with('-') => {
            Ok(Some(Path::new(*path)))
        }
        _ => Err(invalid(
            "expected only --verify-tools <parity.py> for the reuse probe",
        )),
    }
}

pub(super) fn load(path: &Path) -> io::Result<Vec<u8>> {
    let read = fs::metadata(path).and_then(|metadata| {
        if metadata.is_file() {
            fs::read(path)
        } else {
            Err(invalid("not a regular file"))
        }
    });
    read.map_err(|error| {
        invalid(format!(
            "cannot read parity.py at {}: {error}",
            path.display()
        ))
    })
}

pub(super) fn stage(checkout: &Path, parity: &[u8]) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(checkout.join(STAGED))?
        .write_all(parity)
}

pub(super) fn command_after(build_disk_command: &str) -> String {
    // The guest agent supplies its normal job environment. The parity check is
    // last so that it cannot skip the disk checks and its exit reaches the host.
    format!(
        r#"{build_disk_command}ids=$(/bin/ps -o ruid=,uid=,svuid=,rgid=,gid=,svgid= -p $$)
echo "account numbers:" $ids
case " "$ids" " in *" 0 "*|"  ") echo "toolchain verification: the command started with a right of root" >&2; exit 1 ;; esac
/usr/bin/python3 -B - <<'MOTOR_VERIFY_TOOLS'
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys

name = subprocess.check_output(["/usr/bin/id", "-un"], text=True).strip()
uid = os.geteuid()
if name != "motorjob" or uid == 0:
    sys.exit(f"toolchain verification: expected unprivileged motorjob, got {{name!r}} (uid {{uid}})")

manifest = json.loads(Path("/opt/motor/toolchain.json").read_text(encoding="utf-8"))
parity = runpy.run_path("./{STAGED}")
try:
    parity["validate_rebuild_pins"](manifest, required=True)
    actual = parity["capture"](manifest, job=True)
    errors = parity["differences"](manifest, actual, job=True)
except subprocess.CalledProcessError as error:
    if error.stderr:
        print(error.stderr.rstrip(), file=sys.stderr)
    raise
if errors:
    for error in errors:
        print(f"toolchain verification: {{error}}", file=sys.stderr)
    sys.exit(1)
print("{VERIFIED}")
MOTOR_VERIFY_TOOLS
"#
    )
}

pub(super) fn verdict(first: &Run) -> io::Result<()> {
    if let Some(failure) = &first.failure {
        return Err(invalid(format!("first USB VM: {failure}")));
    }
    if first.terminal != Some(Frame::exit(0)) {
        return Err(invalid(format!(
            "first USB VM ended with {:?}",
            first.terminal
        )));
    }
    // Output frames can split the marker anywhere. Only the complete stdout
    // line counts, never stderr or the per-frame lines printed in the log.
    if !first.stdout.lines().any(|line| line == VERIFIED) {
        return Err(invalid(format!("first USB VM did not print {VERIFIED:?}")));
    }
    Ok(())
}
