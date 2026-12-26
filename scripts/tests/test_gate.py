"""Exercise gate orchestration without compiling or contacting a runner."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[2]


class GateTests(unittest.TestCase):
    def setUp(self):
        scratch = Path(os.environ.get("TMPDIR", ROOT / "target/scratch"))
        scratch.mkdir(parents=True, exist_ok=True)
        directory = tempfile.TemporaryDirectory(prefix="gate-tests-", dir=scratch)
        self.addCleanup(directory.cleanup)
        self.base = Path(directory.name)
        self.root = self.base / "source"
        self.root.mkdir()
        self.bin = self.base / "bin"
        self.bin.mkdir()
        self.trace = self.base / "trace"
        self.lanes = self.base / "lanes"
        self.env = os.environ.copy()
        self.env.update(
            PATH=str(self.bin) + os.pathsep + os.environ["PATH"],
            PYTHON=sys.executable,
            MOTOR_GATE_ROOT=str(self.lanes),
            GATE_TRACE=str(self.trace),
            GIT_CONFIG_GLOBAL=os.devnull,
            GIT_CONFIG_NOSYSTEM="1",
        )
        self.put(".gitignore", (ROOT / ".gitignore").read_text())
        self.put("scripts/gate.sh", (ROOT / "scripts/gate.sh").read_text())
        self.put("scripts/gate-lanes.py", (ROOT / "scripts/gate-lanes.py").read_text())
        self.put("scripts/check-cortexkit-layout.sh", (ROOT / "scripts/check-cortexkit-layout.sh").read_text())
        for name in ("no-build-scripts", "source-file-size", "test-binary-fold", "unreachable-modules", "test-dev-binaries", "test-scratch", "subc-daemon-env"):
            self.put(f"scripts/{name}.py", "print('safety check')\n")
        self.put("crates/motor-protocol/tests/generate_vectors.py", "print('vectors checked')\n")
        for name in ("script/runner/test_toolchain_parity.py", "script/boat-image/test_boat_image.py",
                     "script/tenant-image/test_tenant_image.py"):
            self.put(name, "print('pins checked')\n")
        self.tool("uname", "#!/bin/sh\necho Linux\n")
        self.tool("rustc", "#!/bin/sh\necho 'rustc fixture'\n")
        self.tool("rustup", "#!/bin/sh\necho 'target installed'\n")
        self.tool("cargo", """#!/usr/bin/env python3
import json, os, sys
with open(os.environ['GATE_TRACE'], 'a') as out:
    out.write(json.dumps(['cargo', *sys.argv[1:]]) + '\\n')
print('cargo fixture')
if os.environ.get('FAIL_CARGO') and os.environ['FAIL_CARGO'] in ' '.join(sys.argv[1:]):
    sys.exit(7)
""")
        self.tool("bystander", """#!/usr/bin/env python3
import json, os, pathlib, signal, sys, time
name, folder = sys.argv[1], pathlib.Path(sys.argv[2])
stop = folder / 'bystander-stop'
def note(signum, _):
    with open(os.environ['GATE_TRACE'], 'a') as out:
        out.write(json.dumps(['bystander-signal', name, signum]) + '\\n')
signal.signal(signal.SIGTERM, note)
signal.signal(signal.SIGINT, note)
(folder / (name + '.bystander-ready')).touch()
# Leave on our own once told to stop, at the deadline, or if the test folder goes.
deadline = time.monotonic() + 20
while time.monotonic() < deadline and folder.is_dir():
    if stop.exists():
        (folder / (name + '.bystander-ack')).write_text('survived')
        break
    time.sleep(.05)
""")
        self.tool("ck", """#!/usr/bin/env python3
import json, os, pathlib, signal, subprocess, sys, time
args = sys.argv[1:]
cwd = pathlib.Path(args[args.index('--cwd') + 1])
with open(os.environ['GATE_TRACE'], 'a') as out:
    out.write(json.dumps(['ck', *args]) + '\\n')
(cwd.parent / (cwd.name + '.started')).touch()
expected = int(os.environ.get('EXPECT_PARALLEL', '0'))
if expected:
    deadline = time.monotonic() + 5
    while len(list(cwd.parent.glob('*.started'))) < expected:
        if time.monotonic() > deadline:
            sys.exit(9)
        time.sleep(.01)
if cwd.name in os.environ.get('WATCH_LANES', '').split():
    # The gate starts ck in its own session, so our pgid is our pid (we are
    # already a session leader and must not setpgid). Keep a bystander in our
    # group to catch any group signal aimed at this lane's process.
    subprocess.Popen(['bystander', cwd.name, str(cwd.parent)],
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
if cwd.name in os.environ.get('EXIT_EARLY_LANES', '').split():
    sys.exit(0)
if os.environ.get('RUN_UNTIL_STOPPED'):
    def cancel(*_):
        # Cancelling takes a moment; the gate must keep its lock meanwhile.
        time.sleep(.5)
        locked = (cwd.parent / '.lock').is_dir()
        with open(os.environ['GATE_TRACE'], 'a') as out:
            out.write(json.dumps(['cancelled', cwd.name, locked]) + '\\n')
        sys.exit(130)
    signal.signal(signal.SIGTERM, cancel)
    (cwd.parent / (cwd.name + '.ready')).touch()
    time.sleep(60)
if cwd.name == os.environ.get('FAIL_LANE'):
    sys.exit(8)
if os.environ.get('EXECUTE_REMOTE'):
    sys.exit(subprocess.call(['bash', '-c', args[-1]], cwd=cwd))
""")
        self.git("init", "-q")
        self.git("config", "user.name", "Gate test")
        self.git("config", "user.email", "gate-test@localhost")
        self.git("add", ".")
        self.git("commit", "-qm", "fixture")

    def put(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def tool(self, name, text):
        path = self.bin / name
        path.write_text(text)
        path.chmod(0o755)

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.root, env=self.env)

    def run_gate(self, *args, **env):
        return subprocess.run(
            ["bash", "scripts/gate.sh", *args], cwd=self.root,
            env={**self.env, **env}, text=True, capture_output=True, timeout=30,
        )

    def commands(self, tool):
        if not self.trace.exists():
            return []
        return [row for line in self.trace.read_text().splitlines()
                if (row := json.loads(line))[0] == tool]

    def test_fast_never_submits_or_builds(self):
        result = self.run_gate("--fast")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("gate fast PASS", result.stdout)
        self.assertEqual(self.commands("ck"), [])
        self.assertEqual(self.commands("cargo"), [
            ["cargo", "fmt", "--version"], ["cargo", "fmt", "--all", "--check"],
            ["cargo", "metadata", "--locked", "--offline", "--format-version", "1"],
        ])

    def test_fast_failure_stops_before_submission(self):
        result = self.run_gate(FAIL_CARGO="metadata")
        self.assertEqual(result.returncode, 7, result.stdout + result.stderr)
        self.assertIn("gate fast FAIL", result.stdout)
        self.assertEqual(self.commands("ck"), [])
        self.assertFalse(self.lanes.exists())

    def test_fast_refuses_build_scripts_before_submission(self):
        self.put("scripts/no-build-scripts.py", (ROOT / "scripts/no-build-scripts.py").read_text())
        self.put("crates/example/build.rs", "fn main() {}\n")
        result = self.run_gate("--fast")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("per checkout path and per commit", result.stderr)
        self.assertIn("gate fast FAIL", result.stdout)
        self.assertEqual(self.commands("ck"), [])

    def test_all_remote_lanes_start_in_parallel_and_report_failure(self):
        result = self.run_gate(EXPECT_PARALLEL="7", FAIL_LANE="windows-clippy")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        for lane in ("linux-lint", "linux-tests", "mixed-version", "musl", "script-tests", "macos-clippy"):
            self.assertIn(f"gate {lane} PASS", result.stdout)
        self.assertIn("gate windows-clippy FAIL exit=8", result.stdout)
        self.assertEqual(len(self.commands("ck")), 7)
        sizes = {Path(c[c.index("--cwd") + 1]).name: c[4] for c in self.commands("ck")}
        for command in self.commands("ck"):
            self.assertEqual(command[1:4], ["motor", "run", "--vcpus"])
        # No parallel lane holds 16 slots; the script tests need only 4.
        self.assertEqual(sizes, {"linux-tests": "8", "linux-lint": "8", "mixed-version": "8",
                                 "musl": "8", "windows-clippy": "8", "script-tests": "4",
                                 "macos-clippy": "4"})
        # Only the old-client check downloads; every other lane stays offline.
        online = [c for c in self.commands("ck") if "--net" in c]
        self.assertEqual([Path(c[c.index("--cwd") + 1]).name for c in online], ["mixed-version"])

    def test_terminated_gate_cancels_its_jobs_before_it_releases_the_checkouts(self):
        gate = subprocess.Popen(
            ["bash", "scripts/gate.sh", "--lane", "linux-lint", "--lane", "musl"], cwd=self.root,
            env={**self.env, "RUN_UNTIL_STOPPED": "1"}, text=True,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        self.addCleanup(gate.kill)
        deadline = time.monotonic() + 20
        while len(list(self.lanes.glob("*.ready"))) < 2:
            self.assertLess(time.monotonic(), deadline, "the lanes did not start")
            self.assertIsNone(gate.poll())
            time.sleep(.05)
        gate.terminate()
        output, _ = gate.communicate(timeout=30)
        self.assertEqual(gate.returncode, 143, output)
        self.assertEqual(sorted(self.commands("cancelled")),
                         [["cancelled", "linux-lint", True], ["cancelled", "musl", True]])
        self.assertFalse((self.lanes / ".lock").exists())

    def test_termination_signals_only_still_running_children(self):
        gate = subprocess.Popen(
            ["bash", "scripts/gate.sh", "--lane", "linux-lint", "--lane", "musl"], cwd=self.root,
            env={**self.env, "RUN_UNTIL_STOPPED": "1", "WATCH_LANES": "linux-lint musl",
                 "EXIT_EARLY_LANES": "linux-lint"},
            text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            start_new_session=True)
        self.addCleanup(gate.kill)
        gate_dir = self.root / ".cortexkit/internal-docs/gate"
        deadline = time.monotonic() + 20
        while True:
            linux_exited = bool(list(gate_dir.glob("run.*/linux-lint.result")))
            if (linux_exited and (self.lanes / "linux-lint.bystander-ready").exists()
                    and (self.lanes / "musl.bystander-ready").exists()
                    and (self.lanes / "musl.ready").exists()):
                break
            self.assertLess(time.monotonic(), deadline, "lanes did not reach expected state")
            self.assertIsNone(gate.poll(), "gate exited before the test signalled it")
            time.sleep(.05)
        gate.terminate()
        output, _ = gate.communicate(timeout=30)
        self.assertEqual(gate.returncode, 143, output)
        # Both group bystanders confirm they survived, then we read the signal log.
        (self.lanes / "bystander-stop").touch()
        deadline = time.monotonic() + 5
        while not all((self.lanes / f"{lane}.bystander-ack").exists()
                      for lane in ("linux-lint", "musl")):
            self.assertLess(time.monotonic(), deadline, "bystanders did not acknowledge stop")
            time.sleep(.05)
        self.assertEqual(self.commands("bystander-signal"), [])
        # The exited lane is never cancelled again; only the running one is.
        self.assertEqual(self.commands("cancelled"), [["cancelled", "musl", True]])
        self.assertFalse((self.lanes / ".lock").exists())

    def test_interrupting_gate_exits_130_after_cancelling_lanes(self):
        gate = subprocess.Popen(
            ["bash", "scripts/gate.sh", "--lane", "linux-lint"], cwd=self.root,
            env={**self.env, "RUN_UNTIL_STOPPED": "1"}, text=True,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        self.addCleanup(gate.kill)
        deadline = time.monotonic() + 20
        while not list(self.lanes.glob("*.ready")):
            self.assertLess(time.monotonic(), deadline, "the lane did not start")
            self.assertIsNone(gate.poll())
            time.sleep(.05)
        gate.send_signal(signal.SIGINT)
        output, _ = gate.communicate(timeout=30)
        self.assertEqual(gate.returncode, 130, output)
        self.assertEqual(self.commands("cancelled"), [["cancelled", "linux-lint", True]])
        self.assertFalse((self.lanes / ".lock").exists())

    def test_cancellation_uses_no_process_groups_or_signal_names(self):
        gate = (ROOT / "scripts/gate.sh").read_text()
        helper = (ROOT / "scripts/gate-lanes.py").read_text()
        for source in (gate, helper):
            self.assertNotIn("killpg", source)
            self.assertNotIn("pkill", source)
            self.assertNotIn("killall", source)
        self.assertNotIn("set -m", gate)
        self.assertNotIn("stop_lanes", gate)
        self.assertNotIn("os.kill", helper)
        self.assertNotIn("shell=True", helper)

    def test_selected_lane_keeps_source_history_and_reuses_checkout(self):
        self.put("tracked", "original")
        self.put("deleted", "remove me")
        self.git("add", ".")
        self.git("commit", "-qm", "source history")
        ancestor = self.git("rev-parse", "HEAD").decode().strip()
        self.put("tracked", "staged")
        self.git("add", "tracked")
        self.put("tracked", "unstaged")
        (self.root / "deleted").unlink()
        self.put("new source", "untracked")
        (self.root / ".git/info/exclude").write_text("staged-input\n")
        self.put("staged-input", "staged despite ignore rules")
        self.git("add", "-f", "staged-input")
        self.put(".cortexkit/internal-docs/private", "ignored")
        self.put("target/cache", "ignored")
        before = self.git("status", "--porcelain=v1")
        result = self.run_gate("--lane", "linux-lint")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        checkout = self.lanes / "linux-lint"
        self.assertEqual((checkout / "tracked").read_text(), "unstaged")
        self.assertEqual((checkout / "new source").read_text(), "untracked")
        self.assertEqual((checkout / "staged-input").read_text(), "staged despite ignore rules")
        self.assertFalse((checkout / "deleted").exists())
        self.assertFalse((checkout / "target/cache").exists())
        self.assertFalse((checkout / ".cortexkit/internal-docs/private").exists())
        subprocess.run(["git", "merge-base", "--is-ancestor", ancestor, "HEAD"], cwd=checkout, check=True)
        self.assertEqual(self.git("status", "--porcelain=v1"), before)
        (checkout / "target").mkdir()
        (checkout / "target/warm-cache").write_text("keep")
        (self.root / "new source").unlink()
        result = self.run_gate("--lane", "linux-lint")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse((checkout / "new source").exists())
        self.assertEqual((checkout / "target/warm-cache").read_text(), "keep")

    def test_windows_clippy_checks_runner_client_and_every_agent_build(self):
        result = self.run_gate("--lane", "windows-clippy", EXECUTE_REMOTE="1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        clippy = [command for command in self.commands("cargo") if command[1] == "clippy"]
        self.assertEqual(clippy, [
            ["cargo", "clippy", "-p", "motor-runner", "--target", "x86_64-pc-windows-gnu",
             "--lib", "--bins", "--locked", "--", "-D", "warnings"],
            ["cargo", "clippy", "-p", "motor-module", "--target", "x86_64-pc-windows-gnu",
             "--all-targets", "--locked", "--", "-D", "warnings"],
            ["cargo", "clippy", "--manifest-path", "crates/motor-winagent/Cargo.toml",
             "--locked", "--all-targets", "--", "-D", "warnings"],
            ["cargo", "clippy", "--manifest-path", "crates/motor-winagent/Cargo.toml",
             "--locked", "--target", "x86_64-pc-windows-gnu", "--all-targets",
             "--", "-D", "warnings"],
            *(["cargo", "clippy", "--manifest-path", "crates/motor-winagent/Cargo.toml",
               "--locked", "--target", "x86_64-pc-windows-gnu", "--features", probe,
               "--lib", "--bins", "--", "-D", "warnings"]
              for probe in ("hyperv-spike", "hyperv-hvsock")),
        ])

    def test_a_gate_started_on_a_mac_compiles_nothing_there(self):
        self.tool("uname", "#!/bin/sh\necho Darwin\n")
        for mode in ((), ("--serial",)):
            with self.subTest(mode=mode):
                self.trace.unlink(missing_ok=True)
                result = self.run_gate(*mode)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual({command[1] for command in self.commands("cargo")}, {"fmt", "metadata"})
                macos = [c for c in self.commands("ck") if "cargo clippy -p motor-runner -p motor-macvm" in c[-1]]
                self.assertEqual(len(macos), 1)
                self.assertEqual(macos[0][macos[0].index("--platform") + 1], "macos")
                # Every other job stays on Linux.
                self.assertEqual(sum("--platform" in c for c in self.commands("ck")), 1)

    def test_macos_clippy_checks_the_server_agent(self):
        # Its log handling on a Mac compiles nowhere else.
        self.tool("uname", "#!/bin/sh\necho Darwin\n")
        result = self.run_gate("--lane", "macos-clippy", EXECUTE_REMOTE="1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        [clippy] = [command for command in self.commands("cargo") if command[1] == "clippy"]
        self.assertIn("motor-host", clippy)
        self.assertIn("--all-targets", clippy)

    def test_serial_job_continues_after_a_failed_lane(self):
        result = self.run_gate("--serial", "--lane", "linux-lint", "--lane", "windows-clippy",
                               EXECUTE_REMOTE="1", FAIL_CARGO="check --workspace")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("gate linux-lint FAIL exit=7", result.stdout)
        self.assertIn("gate windows-clippy PASS", result.stdout)
        self.assertEqual(len(self.commands("ck")), 1)

    def test_serial_mode_runs_the_old_client_check_as_its_own_network_job(self):
        result = self.run_gate("--serial", "--lane", "linux-lint", "--lane", "mixed-version")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        commands = self.commands("ck")
        self.assertEqual(len(commands), 2)
        self.assertEqual(sum("--net" in c for c in commands), 1)
        serial = next(c for c in commands if "--net" not in c)
        self.assertNotIn("mixed-version.py", serial[-1])
        command = self.commands("ck")[0]
        self.assertEqual(command[command.index("--cwd") + 1], str(self.root))
        self.assertFalse(self.lanes.exists())

    def test_rejects_unowned_checkout(self):
        (self.lanes / "linux-lint").mkdir(parents=True)
        result = self.run_gate("--lane", "linux-lint")
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("Refusing to reset", result.stderr)
        self.assertEqual(self.commands("ck"), [])

    def test_invalid_selection_never_runs_checks(self):
        for args in (("--fast", "--lane", "musl"), ("--lane", "missing"),
                     ("--lane", "musl", "--lane", "musl")):
            with self.subTest(args=args):
                result = self.run_gate(*args)
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertEqual(self.commands("cargo"), [])
        self.assertEqual(self.commands("ck"), [])


if __name__ == "__main__":
    unittest.main()
