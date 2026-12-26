#!/usr/bin/env bash
# Run CI's ordinary gate before pushing. Fast failures never submit remote jobs.
#
# Parity with .github/workflows/ci.yml (all push jobs, including push to main):
# CI job / step                                      -> gate lane
# linux-ordinary / checkout (full history)             -> source snapshots
#   Rust 1.100.0 + rustfmt/clippy, nextest 0.9.152      -> provisioned runner tools
#   Node 24.21.0, Bun 1.4.4, pnpm 11.1.2, JS layout   -> linux-tests (runner tools)
#   Tool versions                                    -> linux-lint, linux-tests
#   Nothing tracked outside .cortexkit allowlist      -> fast
#   Formatting                                       -> fast
#   All-target workspace check, Clippy                -> linux-lint
#   Server binaries build on their own                -> linux-lint
#   Windows Clippy (cross-check, not Windows)         -> windows-clippy (Linux)
#   Prepare SSH fixture + XFS reflink scratch         -> linux-tests (runner setup)
#   Workspace tests, pinned client compatibility     -> linux-tests
#   Protocol vectors                                 -> fast
# linux-musl-runner / checkout, Rust, musl compiler    -> musl (runner tools)
#   Build static tenant runner                       -> musl
# python-safety / checkout, Rust, Python 3.11+         -> snapshots / runner tools
#   binary-fold, unreachable, dev-binaries, scratch,
#   subc-daemon-env                                   -> fast
#   run-script-tests.py                              -> script-tests
#     runner/Boat/tenant source pin freshness subset  -> fast (also script-tests)
# windows-client (tests), windows-client-arm64 (check) -> not in the gate: they
#   need Windows; windows-clippy finds what doesn't compile there
# ci-success / All jobs succeeded                     -> final exit status
#
# GitHub actions (checkout, tool installs/cache, sudo SSH/XFS setup) are not
# replayed: Linux jobs have no host-admin privileges and use the hosted server
# VM's provisioned tools, sshd and reflink scratch instead. The lanes check their
# prerequisites and fail rather than silently omit checks. No hosted-only test
# step is omitted. Operator-only isolation/VM tests are not CI push jobs.
# Extra pre-push checks: fast lockfile/unmerged checks; native macOS clippy.
# Cargo runs serially within each lane; persistent, separate checkouts let lanes
# run in parallel without sharing a remote workspace or losing warm build output.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
root=$(pwd -P)

usage() {
  echo 'Usage: scripts/gate.sh [--fast | --lane NAME ...] [--serial]'
  echo 'Default: fast, then all available lanes in parallel.'
  echo 'Lanes: linux-lint linux-tests mixed-version windows-clippy musl script-tests macos-clippy'
  echo '--lane always runs fast first; --fast submits no jobs and builds nothing.'
  echo '--serial runs remote lanes in one job from this checkout (no side checkouts).'
  echo 'Parallel checkouts: $MOTOR_GATE_ROOT or ~/Work/Projects/CortexKit-scratch/motor-gate/<lane>.'
  echo 'Requires Python 3.11+, Cargo and (for remote lanes) ck motor run.'
}

lanes=()
fast_only=false
serial=false
while [ "$#" -gt 0 ]; do
  case "$1" in
    --help|-h) usage; exit 0 ;;
    --fast) fast_only=true; shift ;;
    --serial) serial=true; shift ;;
    --lane)
      [ "$#" -ge 2 ] || { usage >&2; exit 2; }
      case "$2" in
        linux-lint|linux-tests|mixed-version|windows-clippy|musl|script-tests|macos-clippy) ;;
        *) echo "Unknown lane: $2" >&2; exit 2 ;;
      esac
      for lane in "${lanes[@]+${lanes[@]}}"; do
        [ "$lane" != "$2" ] || { echo "Duplicate lane: $2" >&2; exit 2; }
      done
      lanes+=("$2"); shift 2 ;;
    *) usage >&2; exit 2 ;;
  esac
done
if $fast_only && [ "${#lanes[@]}" -ne 0 ]; then
  echo '--fast cannot be combined with --lane' >&2
  exit 2
fi
if [ "${#lanes[@]}" -eq 0 ] && ! $fast_only; then
  lanes=(linux-lint linux-tests mixed-version windows-clippy musl script-tests)
  if [ "$(uname -s)" = Darwin ] && command -v cargo >/dev/null; then
    lanes+=(macos-clippy)
  fi
fi

# macOS's system Python is too old for tomllib in the safety checks.
python=${PYTHON:-}
if [ -z "$python" ]; then
  for candidate in python3 python3.14 python3.13 python3.12 python3.11; do
    if command -v "$candidate" >/dev/null && "$candidate" -c 'import tomllib' 2>/dev/null; then
      python=$candidate
      break
    fi
  done
fi
[ -n "$python" ] || { echo 'Python 3.11+ is required (or set PYTHON)' >&2; exit 2; }

unset GIT_CONFIG_COUNT GIT_CONFIG_KEY_0 GIT_CONFIG_VALUE_0
export CARGO_TERM_COLOR=never
fast() {
  local unmerged
  unmerged=$(git diff --name-only --diff-filter=U) || return
  if [ -n "$unmerged" ]; then
    printf 'Unresolved merge files:\n%s\n' "$unmerged" >&2
    return 1
  fi
  cargo fmt --version || return
  cargo fmt --all --check || return
  # Resolve the entire graph: --no-deps can miss a stale lockfile.
  cargo metadata --locked --offline --format-version 1 >/dev/null || return
  bash scripts/check-cortexkit-layout.sh || return
  "$python" crates/motor-protocol/tests/generate_vectors.py --check || return
  # Source digests and manifests must be fresh before spending time compiling.
  "$python" script/runner/test_toolchain_parity.py \
    ParityTests.test_host_file_contract_requires_valid_pins_and_metadata \
    ParityTests.test_trusted_compiler_wrapper_hash_matches_runner_source || return
  "$python" script/boat-image/test_boat_image.py RecipeTests.test_pins_match_real_runner_inputs || return
  "$python" script/tenant-image/test_tenant_image.py ImageTests.test_pins_cover_real_runner_inputs || return
  local check
  for check in no-build-scripts source-file-size test-binary-fold unreachable-modules test-dev-binaries test-scratch subc-daemon-env; do
    "$python" "scripts/$check.py" || return
  done
}

start=$SECONDS
if fast; then
  echo "gate fast PASS ($((SECONDS - start))s)"
else
  code=$?
  echo "gate fast FAIL exit=$code ($((SECONDS - start))s)"
  exit "$code"
fi
$fast_only && exit 0

command_for() {
  case "$1" in
    linux-lint) printf '%s\n' '
      rustc --version
      cargo --version
      cargo check --workspace --all-targets --locked
      cargo clippy --workspace --all-targets --locked -- -D warnings
      # Hosts build these one package at a time, without dev-dependencies.
      cargo check -p motor-host --lib --bins --locked
      cargo check -p motor-vm-helper --lib --bins --locked' ;;
    linux-tests) printf '%s\n' '
      node --version; npm --version; bun --version; pnpm --version
      /usr/local/bin/node --version
      /usr/local/bin/npm --version
      /usr/local/bin/pnpm --version
      rustc --version; cargo --version; cargo fmt --version
      cargo nextest --version; python3 --version
      test -x /usr/sbin/sshd
      test -n "${TMPDIR:-}" && test -d "$TMPDIR"
      scratch=$(mktemp -d "$TMPDIR/motor-gate.XXXXXX")
      trap '\''rm -rf "$scratch"'\'' EXIT
      printf reflink >"$scratch/source"
      cp --reflink=always "$scratch/source" "$scratch/copy"
      cargo nextest run --workspace --locked --no-tests fail --no-fail-fast
      # The Windows guest agent is its own Cargo project, outside the workspace,
      # so the workspace run above never tests it.
      cargo nextest run --manifest-path crates/motor-winagent/Cargo.toml --locked --no-tests fail' ;;
    mixed-version) printf '%s\n' '
      # The old-client check builds pinned production revisions, which must be
      # downloaded, so this is the only lane sent with --net (jobs set
      # CARGO_NET_OFFLINE=true even then). It stays apart from linux-tests: a
      # network job mounts a private Cargo overlay that some runner tests find
      # in the live mount table and cannot read.
      CARGO_NET_OFFLINE=false python3 scripts/mixed-version.py' ;;
    windows-clippy) printf '%s\n' '
      rustup target add x86_64-pc-windows-gnu
      cargo clippy -p motor-runner --target x86_64-pc-windows-gnu --lib --bins --locked -- -D warnings
      # The C code of the TLS and SQLite libraries needs x86_64-w64-mingw32-gcc.
      cargo clippy -p motor-module --target x86_64-pc-windows-gnu --all-targets --locked -- -D warnings
      cargo clippy --manifest-path crates/motor-winagent/Cargo.toml --locked --all-targets -- -D warnings
      # Without a feature this is the agent that ships; each feature builds a probe.
      cargo clippy --manifest-path crates/motor-winagent/Cargo.toml --locked --target x86_64-pc-windows-gnu --all-targets -- -D warnings
      cargo clippy --manifest-path crates/motor-winagent/Cargo.toml --locked --target x86_64-pc-windows-gnu --features hyperv-spike --lib --bins -- -D warnings
      cargo clippy --manifest-path crates/motor-winagent/Cargo.toml --locked --target x86_64-pc-windows-gnu --features hyperv-hvsock --lib --bins -- -D warnings' ;;
    musl) printf '%s\n' '
      command -v musl-gcc >/dev/null || { echo "musl-gcc is required; install musl-tools" >&2; exit 1; }
      rustup target add x86_64-unknown-linux-musl
      export CC_x86_64_unknown_linux_musl=musl-gcc
      cargo build --locked --target x86_64-unknown-linux-musl -p motor-runner' ;;
    script-tests) printf '%s\n' '
      python3 --version
      python3 scripts/run-script-tests.py' ;;
    macos-clippy) printf '%s\n' '
      test "$(uname -s)" = Darwin
      cargo clippy -p motor-runner -p motor-macvm -p motor-macagent -p motor-module -p motor-host -p motor-vm-helper --all-targets --locked -- -D warnings' ;;
  esac
}

mkdir -p .cortexkit/internal-docs/gate
logs=$(mktemp -d "$root/.cortexkit/internal-docs/gate/run.XXXXXX")
pids=()
locked=false
finished=false
# Ends the lanes and waits for them, so that the next gate doesn't reset a
# checkout whose job still runs. Each lane is a process group: the shell that
# leads it would not pass the signal on to `ck motor run`, which cancels its job
# on the first signal and waits for the outcome.
stop_lanes() {
  local pid signal waited
  for signal in TERM TERM KILL; do
    waited=0
    for pid in "${pids[@]+${pids[@]}}"; do kill "-$signal" -- "-$pid" 2>/dev/null || true; done
    for pid in "${pids[@]+${pids[@]}}"; do
      while kill -0 -- "-$pid" 2>/dev/null; do
        [ "$waited" -lt 300 ] || break 2
        waited=$((waited + 1))
        sleep 0.2
      done
    done
    [ "$waited" -ge 300 ] || return 0
  done
}
cleanup() {
  local status=$?
  trap '' INT TERM
  stop_lanes
  if $locked; then
    rm -f "$lane_root/.lock/pid"
    rmdir "$lane_root/.lock"
  fi
  # macOS /bin/bash 3.2 exits 0, with $? reading 0 here too, when an unbound
  # variable stops a `set -euo pipefail` script that has an EXIT trap. A gate
  # that ran nothing would then pass, so an exit 0 counts only when the script
  # reached its intended end.
  if [ "$status" -ne 0 ]; then exit "$status"; fi
  $finished || { echo "gate FAIL: stopped before its end (unexpected error)" >&2; exit 1; }
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

remote_lanes=()
native=false
for lane in "${lanes[@]}"; do
  if [ "$lane" = macos-clippy ]; then native=true; else remote_lanes+=("$lane"); fi
done
if [ "${#remote_lanes[@]}" -gt 0 ]; then
  command -v ck >/dev/null || { echo 'ck motor run is required' >&2; exit 2; }
fi
if [ "${#remote_lanes[@]}" -gt 0 ] && ! $serial; then
  # Stable sibling roots preserve each remote workspace's warm Cargo output.
  # Nested roots are refused by the runner, even if they have separate .git dirs.
  lane_root=${MOTOR_GATE_ROOT:-"$HOME/Work/Projects/CortexKit-scratch/motor-gate"}
  mkdir -p "$lane_root"
  lane_root=$(cd "$lane_root" && pwd -P)
  case "$lane_root/" in
    "$root/"*) echo 'Lane checkouts must be outside the caller checkout' >&2; exit 2 ;;
  esac
  if ! mkdir "$lane_root/.lock" 2>/dev/null; then
    echo "Another gate owns $lane_root/.lock; wait for it, or remove a stale lock after checking its pid" >&2
    exit 2
  fi
  locked=true
  echo "$$" >"$lane_root/.lock/pid"
  # An alternate index captures staged AND unstaged source without touching the
  # caller's index, branch or files. A temporary commit carries complete history
  # for mixed-version.py and makes resets remove stale source from earlier runs.
  source_index=$(git rev-parse --git-path index)
  snapshot=$(
    set -e
    export GIT_INDEX_FILE="$logs/source.index"
    cp "$source_index" "$GIT_INDEX_FILE"
    git add -A -- .
    git rm -r --cached --quiet --ignore-unmatch -- target
    tree=$(git write-tree)
    printf '%s\n' 'Gate source snapshot' | git -c user.name='Motor gate' -c user.email='gate@localhost' commit-tree "$tree" -p HEAD
  )
  for lane in "${remote_lanes[@]}"; do
    checkout="$lane_root/$lane"
    # A worktree of this repository, not a clone: the servers then start a lane
    # without a disk of its own from another checkout's finished build.
    if [ "$(cat "$checkout/.git/motor-gate-owned" 2>/dev/null)" = motor-gate ]; then
      rm -rf "$checkout" # a clone made by an earlier version of this script
    fi
    if [ ! -e "$checkout" ]; then
      git worktree add --quiet --force --detach --no-checkout "$checkout" "$snapshot"
      echo 'motor-gate' >"$(git -C "$checkout" rev-parse --absolute-git-dir)/motor-gate-owned"
    fi
    if [ "$(git -C "$checkout" rev-parse --show-toplevel 2>/dev/null)" != "$checkout" ] ||
      [ "$(cat "$(git -C "$checkout" rev-parse --absolute-git-dir)/motor-gate-owned" 2>/dev/null)" != motor-gate ]; then
      echo "Refusing to reset a checkout not created by this gate: $checkout" >&2
      exit 2
    fi
    git -C "$checkout" fetch --quiet --no-tags "$root" "$snapshot"
    git -C "$checkout" reset --quiet --hard FETCH_HEAD
  done
fi

body_for() {
  printf '%s\n' 'set -euo pipefail
unset GIT_CONFIG_COUNT GIT_CONFIG_KEY_0 GIT_CONFIG_VALUE_0
export CARGO_TERM_COLOR=never'
  command_for "$1"
}

if $serial && [ "${#remote_lanes[@]}" -gt 0 ]; then
  serial_body='set -uo pipefail; failed=0'
  online=false
  for lane in "${remote_lanes[@]}"; do
    # mixed-version needs network; it runs as its own job beside the serial one.
    if [ "$lane" = mixed-version ]; then online=true; continue; fi
    printf -v quoted '%q' "$(body_for "$lane")"
    serial_body+="
start=\$SECONDS; code=0
bash -c $quoted || code=\$?
if [ \"\$code\" -eq 0 ]; then result=PASS; else result=FAIL; failed=1; fi
echo \"gate $lane \$result exit=\$code (\$((SECONDS - start))s)\""
  done
  serial_body+=$'\nexit "$failed"'
  lanes=(remote-serial)
  $online && lanes+=(mixed-version)
  # Native macOS lint cannot run inside the Linux serial job.
  $native && lanes+=(macos-clippy)
fi

# Size each remote lane to what it uses. Measured on 14 Nov 2026, the test lane
# kept on average 5.3 of 16 vCPUs busy while building and 7.4 while running
# tests, and never more than 14; on 8 it takes about 8% longer, at half the
# slots. Lint and single-target builds finish within its time on 8, and the
# script tests are mostly single-threaded Python. Oversized lanes hold server
# slots that other seats' jobs wait for.
lane_vcpus() {
  case "$1" in
    remote-serial) echo 16 ;;
    script-tests) echo 4 ;;
    *) echo 8 ;;
  esac
}

# On a busy night a lane can wait longer than the default 30 minutes for a
# server, and one expired wait throws away the whole gate run. Lanes that only
# compile may also run on overflow machines; the lanes that run tests stay on
# the registered servers, where their results are comparable.
lane_placement() {
  echo --queue-wait 10800
  case "$1" in
    linux-lint | windows-clippy | musl) echo --allow-spill ;;
  esac
}

echo "gate logs: $logs"
# Job control gives each lane its own process group, see stop_lanes.
set -m
# lane_placement prints separate arguments on purpose.
# shellcheck disable=SC2046
for lane in "${lanes[@]}"; do
  (
    start=$SECONDS
    code=0
    body=$(body_for "$lane")
    if [ "$lane" = macos-clippy ]; then
      bash -c "$body" >"$logs/$lane.log" 2>&1 || code=$?
    elif [ "$lane" = remote-serial ]; then
      ck motor run --vcpus "$(lane_vcpus "$lane")" $(lane_placement "$lane") --cwd "$root" -- "$serial_body" >"$logs/$lane.log" 2>&1 || code=$?
    elif [ "$lane" = mixed-version ]; then
      # Serial mode makes no lane checkouts, so lane_root is unset there.
      if $serial; then cwd=$root; else cwd="$lane_root/$lane"; fi
      ck motor run --vcpus "$(lane_vcpus "$lane")" $(lane_placement "$lane") --net --cwd "$cwd" -- "$body" >"$logs/$lane.log" 2>&1 || code=$?
    else
      ck motor run --vcpus "$(lane_vcpus "$lane")" $(lane_placement "$lane") --cwd "$lane_root/$lane" -- "$body" >"$logs/$lane.log" 2>&1 || code=$?
    fi
    echo "$code $((SECONDS - start))" >"$logs/$lane.result"
  ) </dev/null &
  pids+=("$!")
done
set +m

failed=0
for index in "${!lanes[@]}"; do
  lane=${lanes[$index]}
  wait "${pids[$index]}" || true
  if [ "$lane" = remote-serial ]; then
    grep '^gate ' "$logs/$lane.log" || true
  fi
  if [ -f "$logs/$lane.result" ]; then
    read -r code elapsed <"$logs/$lane.result"
  else
    code=1; elapsed=unknown
  fi
  if [ "$code" -eq 0 ]; then
    echo "gate $lane PASS (${elapsed}s)"
  else
    echo "gate $lane FAIL exit=$code (${elapsed}s); log: $logs/$lane.log"
    failed=1
  fi
done
pids=()
finished=true
exit "$failed"
