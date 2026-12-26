#!/usr/bin/env python3
"""Run gate lanes as direct children and cancel them without process groups.

Usage: gate-lanes.py LOGS_DIR LOCK_DIR [LANE ARGC CK_ARG...]...

gate.sh execs this script after taking LOCK_DIR (an empty LOCK_DIR means there is
no lock to release), so this process keeps the lane lock until it exits. Each lane
runs its CK_ARG vector (which starts with ck) directly, with no shell wrapper, in
its own session, and redirects output to LOGS_DIR/LANE.log.

On SIGINT or SIGTERM, unfinished lanes get one SIGTERM each, 60 seconds total to
finish, then SIGKILL to any still running. Lanes are reaped before LOCK_DIR is
removed. Exit status is 130 for SIGINT and 143 for SIGTERM, otherwise the lane
pass/fail status (0 or 1); invalid or empty lane input exits 2.
"""
from dataclasses import dataclass
from pathlib import Path
import signal
import subprocess
import sys
import time


@dataclass
class Lane:
    name: str
    log_path: Path
    result_path: Path
    start: float
    proc: subprocess.Popen
    code: int | None = None
    elapsed: int | None = None


def parse_specs(fields: list[str]) -> list[tuple[str, list[str]]]:
    specs = []
    i = 0
    while i < len(fields):
        if i + 2 > len(fields):
            raise ValueError("truncated lane record")
        name = fields[i]
        count = int(fields[i + 1])
        command = fields[i + 2 : i + 2 + count]
        if count < 1 or len(command) != count:
            raise ValueError(f"invalid command length for lane {name}")
        specs.append((name, command))
        i += 2 + count
    return specs


def check_exit(lane: Lane) -> bool:
    """Reap lane if it exited and record its fields; return True once it exited."""
    if lane.code is not None:
        return True
    returncode = lane.proc.poll()
    if returncode is None:
        return False
    lane.code = returncode if returncode >= 0 else 128 - returncode
    lane.elapsed = int(time.monotonic() - lane.start)
    try:
        lane.result_path.write_text(f"{lane.code} {lane.elapsed}\n")
    except OSError:
        # Result files are diagnostics only; verdict and reaping use fields/poll.
        pass
    return True


def cancel_and_reap(lanes: list[Lane]) -> None:
    deadline = time.monotonic() + 60.0
    # Only signal our own direct children that poll() has not reaped: signalling
    # a group or a stale pid could reach unrelated processes on this machine.
    # Never touch result files here: reaping must not depend on disk writes.
    for lane in lanes:
        if lane.proc.poll() is None:
            lane.proc.terminate()
    while time.monotonic() < deadline:
        running = 0
        for lane in lanes:
            if lane.proc.poll() is None:
                running += 1
        if running == 0:
            return
        time.sleep(0.05)
    for lane in lanes:
        if lane.proc.poll() is None:
            lane.proc.kill()
    for lane in lanes:
        lane.proc.wait()


def release_lock(lock_dir: Path) -> None:
    try:
        (lock_dir / "pid").unlink(missing_ok=True)
        lock_dir.rmdir()
    except FileNotFoundError:
        pass


def report(lanes: list[Lane]) -> int:
    failed = False
    for lane in lanes:
        if lane.name == "remote-serial" and lane.log_path.exists():
            with lane.log_path.open(encoding="utf-8", errors="replace") as log_file:
                for line in log_file:
                    if line.startswith("gate "):
                        print(line.rstrip("\n"))
        code = lane.code if lane.code is not None else 1
        elapsed = lane.elapsed if lane.elapsed is not None else "unknown"
        if code == 0:
            print(f"gate {lane.name} PASS ({elapsed}s)")
        else:
            print(f"gate {lane.name} FAIL exit={code} ({elapsed}s); log: {lane.log_path}")
            failed = True
    return 1 if failed else 0


def main() -> int:
    if len(sys.argv) < 3:
        print(f"Usage: {sys.argv[0]} LOGS_DIR LOCK_DIR [LANE ARGC CK_ARG...]...", file=sys.stderr)
        return 2
    logs_dir = Path(sys.argv[1])
    lock_dir = Path(sys.argv[2]) if sys.argv[2] else None

    cancel_signal = None

    def on_signal(signum, _frame):
        # Only record the signal here: cleanup runs in normal control flow, so a
        # child being created cannot be missed by the cancel pass.
        nonlocal cancel_signal
        if cancel_signal is None:
            cancel_signal = signum

    signal.signal(signal.SIGINT, on_signal)
    signal.signal(signal.SIGTERM, on_signal)

    lanes: list[Lane] = []
    try:
        specs = parse_specs(sys.argv[3:])
        if not specs:
            print("gate-lanes: no lanes to run", file=sys.stderr)
            return 2

        for name, command in specs:
            if cancel_signal is not None:
                break
            log_path = logs_dir / f"{name}.log"
            result_path = logs_dir / f"{name}.result"
            start = time.monotonic()
            with log_path.open("wb") as log_file:
                # Own session per lane: an interactive Ctrl-C goes to this helper
                # alone, so each lane gets one forwarded TERM, not INT plus TERM.
                proc = subprocess.Popen(
                    command,
                    stdin=subprocess.DEVNULL,
                    stdout=log_file,
                    stderr=subprocess.STDOUT,
                    start_new_session=True,
                )
            lanes.append(Lane(name, log_path, result_path, start, proc))

        while cancel_signal is None:
            running = 0
            for lane in lanes:
                if not check_exit(lane):
                    running += 1
            if running == 0:
                break
            time.sleep(0.05)

        if cancel_signal is not None:
            cancel_and_reap(lanes)
            return 128 + cancel_signal
        return report(lanes)
    except BaseException:
        cancel_and_reap(lanes)
        raise
    finally:
        if lock_dir is not None:
            release_lock(lock_dir)


if __name__ == "__main__":
    sys.exit(main())
