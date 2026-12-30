#!/bin/bash
# Operator probe for build disks in macOS job VMs. Run it on the macOS VM host,
# as the account that builds images (not root). It needs no installed runner:
#
#   script/macos-runner/build-disk-probe.sh <motor-macvm> <sealed-image> <new work directory>
#     [--verify-tools <parity.py> | --graphics --boots N [--neighbour-build --neighbour-source <motor-checkout> --neighbour-cargo-home <cargo-home>]]
#
# <motor-macvm> is the VM helper built from this checkout and signed with
# virtualization.entitlements, as for image building. <sealed-image> is a sealed
# image directory whose guest agent speaks macOS protocol version 3; it is only
# cloned, never written. The work directory must not exist yet; the VMs, disks
# and shares the probe creates go there, never in a runner's state root. Only
# the log is written beside it, as <work directory>.log, so it outlives the
# work directory's deletion.
#
# By default, the probe checks reuse. For each attachment, first virtio block
# and then USB mass storage, it boots two job VMs one after the other, each
# from a fresh APFS clone of the image, through the runner's job helper:
#
# 1. In VM A the image's guest agent finds the blank build disk, formats it,
#    mounts it at /private/var/motor/build and runs a command that prints the
#    mount line (with its flags), what diskutil says about the device (internal
#    or removable, encrypted or not), the checkout's target link and
#    CARGO_TARGET_DIR, writes a file into the checkout root, pauses 3 s, builds
#    a small Cargo package, waits 11 s and writes a marker file.
# 2. After VM A has stopped, VM B gets VM A's disk, as the runner hands a
#    checkout's kept disk to its next job. Its agent mounts the existing volume,
#    or prints "the build disk could not be used (<mount error>)" and reformats.
#    The command prints the mount line, does the same steps and reads the marker.
#
# Each VM is set up as the runner sets up a job: workspace and cargo-home
# shares, a checkout whose directories have mode 0700 and whose target is a
# link to /private/var/motor/build, and a returned file under target/
# (debug/buildcheck) that the agent copies out of the volume into the
# cargo-home share. After every step the command prints "check <step>: volume"
# or "check <step>: share (...)" when target/ or CARGO_TARGET_DIR no longer
# reaches the build volume; a volume mounted over the shared target/ directory
# stopped being reached about 3.5 s after mounting. After each VM stops, the
# probe lists the agent's returns directory ("returns:" lines), which must hold
# only the returned file, and reads the checkout's target link ("target link:").
# The probe does not reproduce the runner's Git checkout, read-only sealing of
# source files, source timestamps or caller environment.
#
# Each build disk is a sparse file of 128 GiB, the exact size by which the agent
# recognizes it; it allocates only what the guests write.
#
# Output lines: "stdout:"/"stderr:" are the guest command's, "helper:" the job
# helper's status reports, "returns:" and "target link:" what the host found
# after the VM stopped, and "RESULT <bus>:" the verdict for each attachment.
# If the build mount or target stops reaching the volume, the agent also prints
# a "motor: build-volume diagnostic watch:" line saying how long after mounting
# that happened; a healthy run prints none. With USB, the attachment job VMs
# now use, the reuse probe exits 0 only when target/ reached the volume at
# every step in both VMs, the agent reported the build disk released
# ("agent: build disk released: true"), the returns directory held only the
# returned file, target was still the link, and VM B mounted VM A's volume.
#
# With --verify-tools, pass a trusted copy of script/macos-runner/parity.py.
# In addition to the reuse checks, the first USB guest verifies the sealed
# toolchain as motorjob. Success is reported as RESULT tools with the guest's
# "verified: motorjob Go and Intel Rust" marker.
#
# With --graphics --boots N the probe boots N fresh clones in sequence, each
# with one graphics device and a fresh blank USB build disk. Each command
# samples the mount and first appearance of WindowServer and loginwindow every
# 100 ms for 120 s, printing changes only, then prints up to 300 lines of
# matching guest unified logs (or the job account's refusal). RESULT graphics
# lines give first-seen times and the first observed loss in milliseconds from
# the start of sampling. Loss is an observation, not a failed run.
#
# --neighbour-build keeps one additional graphics VM beside those boots.
# Supply a Motor checkout (the probe stages its committed HEAD) and a Cargo
# home with the lockfile's macOS dependencies already cached. The probe stages
# only registry/ and git/ from that Cargo home and checks dependencies offline
# before it boots either VM. The neighbour repeatedly builds motor-runner in
# release mode offline on its own USB build volume. On loss in either VM, the
# probe finishes the current observation but does not start another boot.
# RESULT neighbour: reports the build VM separately. If only the agent saw
# the loss, the time is measured from mounting rather than from sampling.
#
# The full log is kept beside the work directory as <work directory>.log. The
# work directory (including the neighbour's disk) is deleted afterwards unless
# MOTOR_PROBE_KEEP=1 is set.
set -euo pipefail

if [[ $# -ne 3 && $# -ne 6 && $# -ne 11 ]] &&
  [[ $# -ne 5 || "$4" != --verify-tools || -z "$5" || "$5" == -* ]]; then
  echo "usage: $0 <motor-macvm> <sealed-image> <new work directory> [--verify-tools <parity.py> | --graphics --boots N [--neighbour-build --neighbour-source <motor-checkout> --neighbour-cargo-home <cargo-home>]]" >&2
  exit 2
fi
helper=$1
image=$2
work=$3
shift 3
fail() { echo "refused: $*" >&2; exit 2; }

[[ "$(uname -s)" == Darwin ]] || fail "run this on the macOS VM host"
[[ $EUID -ne 0 ]] || fail "run this as the image-building account, not root"
for path in "$helper" "$image" "$work"; do
  [[ "$path" == /* ]] || fail "$path is not an absolute path"
done
[[ -x "$helper" && -f "$helper" ]] || fail "$helper is not an executable file"
[[ -d "$image" ]] || fail "$image is not a directory"
[[ ! -e "$work" && ! -e "$work.log" ]] || fail "$work or $work.log already exists; name a new directory"
parent=$(dirname "$work")
[[ -d "$parent" ]] || fail "$parent does not exist"
image_real=$(cd "$image" && pwd -P)
parent_real=$(cd "$parent" && pwd -P)
# The helper wants normalized absolute paths.
work=$parent_real/$(basename "$work")
case "$parent_real/" in
  "$image_real"/*) fail "the work directory must not be inside the image" ;;
esac
# A runner's state root holds its kept build disks in targets/ and its tool
# copies in tools/. Refuse to work anywhere below one.
directory=$parent_real
while :; do
  if [[ -d "$directory/targets" && -d "$directory/tools" ]]; then
    fail "$directory looks like a runner state root; choose a work directory outside it"
  fi
  [[ "$directory" == / ]] && break
  directory=$(dirname "$directory")
done
if ! /usr/bin/codesign -d --entitlements - "$helper" 2>/dev/null |
  grep -q com.apple.security.virtualization; then
  fail "$helper lacks the virtualization entitlement; sign it with script/macos-runner/virtualization.entitlements"
fi

# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
  if [[ "${MOTOR_PROBE_KEEP:-}" != 1 && -d "$work" ]]; then
    # Clones keep the image's read-only files; the directories are the probe's own.
    chmod -R u+w "$work" 2>/dev/null || true
    rm -rf "$work"
  fi
}
trap cleanup EXIT

status=0
"$helper" build-disk-probe "$image_real" "$work" "$@" 2>&1 | tee "$work.log" || status=$?
echo
echo "summary:"
grep -E '^(RESULT|(neighbour: )?(stdout: (mount|diskutil|target|cargo-target-dir|check [a-z-]+|cargo):|stderr: motor:|agent: build disk released|returns:|target link:))' "$work.log" || true
echo "full log: $work.log"
exit "$status"
