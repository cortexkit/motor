#!/usr/bin/env python3
"""Qualification readiness tests with mocked service states and in-memory pipes."""
import base64
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import queue
import re
import shutil
import struct
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch
from typing import Any, BinaryIO, Optional, Union

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("windows_qualification_jobs", HERE / "qualify-jobs.py")
assert SPEC is not None and SPEC.loader is not None
JOBS: Any = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(JOBS)


def _wire(value):
    payload = json.dumps(value).encode()
    return struct.pack(">I", len(payload)) + payload


def status_reply(ready=True, detail=None):
    agent = dict(ready=ready, parent_agent_sha256="A" * 64, release_agent_sha256="A" * 64, detail=detail)
    return _wire(dict(type="status_reply", health=dict(windows_guest_agent=agent)))


def hello(version=1, platform="windows", agent_ready=True, agent_detail=None):
    return _wire(dict(type="hello", protocol_version=version, platforms=[platform])) + status_reply(agent_ready, agent_detail)



class ClockProbeTests(unittest.TestCase):
    def test_clock_sample_is_compared_live_and_can_span_output_frames(self):
        probe = JOBS.ClockProbe()
        probe.observe(b"MOTOR_CLOCK_", 1_800_000_000)
        probe.observe(b"UTC=1800000000\r\n", 1_800_000_001)
        self.assertEqual(probe.samples, [dict(guest_seconds=1_800_000_000, host_seconds=1_800_000_001)])

    def test_clock_offset_in_either_direction_fails_qualification(self):
        for offset in [-3600, -6, 6, 3600]:
            probe = JOBS.ClockProbe()
            with self.assertRaisesRegex(RuntimeError, "guest clock differs from host UTC"):
                probe.observe(f"MOTOR_CLOCK_UTC={1_800_000_000 + offset}\n".encode(), 1_800_000_000)

    def test_clock_setter_precedes_all_guest_job_preparation(self):
        agent = (HERE.parents[1] / "crates/motor-winagent/src/main.rs").read_text()
        serve = agent[agent.index("    fn serve("):]
        self.assertLess(serve.index("clock::synchronize"), serve.index("mount_cache(&mut protocol"))
        self.assertLess(serve.index("return Err(reason.into())"), serve.index("mount_cache(&mut protocol"))


class Bridge:
    def __init__(self, wire=b"", diagnostic=b"", running=False, hung=False):
        self.stdin = io.BytesIO()
        self.stdout = io.BytesIO(wire)
        self.diagnostic = diagnostic
        self.returncode = None if running else 1
        self.hung = hung
        self.killed = False
        self.reaped = False
        self.log: Optional[BinaryIO] = None

    def poll(self):
        return self.returncode

    def terminate(self):
        self.returncode = 0

    def kill(self):
        self.killed = True
        self.returncode = -9

    def wait(self, timeout):
        if self.hung and not self.killed:
            raise subprocess.TimeoutExpired("fake bridge", timeout)
        self.reaped = True
        return self.returncode


class Clock:
    def __init__(self):
        self.now = 0.0

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


class QualificationReadinessTests(unittest.TestCase):
    def test_real_jobs_check_jq_and_cache_drive_even_with_a_custom_gate(self):
        source = (HERE / "qualify-jobs.py").read_text()
        self.assertIn('+ JQ_VERSION_CHECK + " || exit $?; " + ', source)
        self.assertIn('+ CACHE_DRIVE_CHECK + " || exit $?; " + ', source)
        script = base64.b64decode(JOBS.CACHE_DRIVE_CHECK.split()[-1]).decode("utf-16le")
        for required in (
            "& jq.exe --version", "'jq-1.8.2'", "'C:\\Program Files\\jq\\jq.exe'",
            "Test-Path -LiteralPath 'T:\\' -PathType Container",
            "fsutil.exe reparsepoint query 'T:\\'", "not a reparse point",
            "[IO.File]::WriteAllText(('T:\\'+$probe),'drive cache')",
            "[IO.File]::ReadAllText(('C:\\t\\'+$probe)) -cne 'drive cache'",
            "[IO.File]::WriteAllText(('C:\\t\\'+$probe),'folder cache')",
            "[IO.File]::ReadAllText(('T:\\'+$probe)) -cne 'folder cache'",
        ):
            self.assertIn(required, script)
        # The mount folder's ACL is not the volume root's, so comparing them
        # fails on a correct image; the round trip above is the proof.
        self.assertNotIn("Get-Acl", script)

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash version guard")
    def test_jq_version_check_rejects_wrong_missing_and_failed_jq(self):
        for version, code in (("jq-1.8.2", 0), ("jq-1.8.2\r", 0), ("jq-1.8.1", 0), ("jq-1.8.20", 0), ("", 127), ("jq-1.8.2", 1)):
            with self.subTest(version=version, code=code):
                command = f"jq() {{ printf '%s\\n' '{version}'; return {code}; }}; " + JOBS.JQ_VERSION_CHECK
                result = subprocess.run(["bash", "-c", command], capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, version.rstrip("\r") == "jq-1.8.2" and code == 0, result.stderr)

    def test_real_jobs_check_bun_even_with_a_custom_gate(self):
        source = (HERE / "qualify-jobs.py").read_text()
        self.assertIn('+ BUN_VERSION_CHECK + " || exit $?; " + ', source)

    def test_real_jobs_check_go_even_with_a_custom_gate(self):
        source = (HERE / "qualify-jobs.py").read_text()
        self.assertTrue('+ GO_CHECK + " || exit $?; " + ' in source, "the real jobs must require the Go check")

    def test_go_protection_requires_native_tools_and_create_new_markers(self):
        probe = re.search(r"pwsh -NoProfile -NonInteractive -EncodedCommand (\S+)", JOBS.GO_CHECK)
        if probe is None:
            self.fail("Go qualification must run the native protection probe")
        script = base64.b64decode(probe[1]).decode("utf-16le")
        for required in (
            "@('go.exe', 'gofmt.exe')",
            "(Get-Command $tool -CommandType Application -ErrorAction Stop).Source",
            r'$actual -ine "C:\Go\bin\$tool"',
            r"@('C:\Go', 'C:\Go\bin', 'C:\Go\src')",
            "Join-Path $directory ('motor-go-probe-' + [Guid]::NewGuid() + '.tmp')",
            "[IO.File]::Open($marker, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)",
            "if ($_.Exception.GetBaseException() -is [UnauthorizedAccessException]) { continue }\n        throw",
            "try { $file.Dispose() } finally { [IO.File]::Delete($marker) }",
            'throw "Go install directory is writable: $directory"',
        ):
            self.assertTrue(required in script, f"missing protection check: {required}")
        self.assertEqual(script.count("[IO.File]::Delete("), 1)
        self.assertLess(script.index("[IO.FileMode]::CreateNew"), script.index("[UnauthorizedAccessException]"))
        self.assertLess(script.index("[UnauthorizedAccessException]"), script.index("[IO.File]::Delete("))

    def test_go_file_protection_only_accepts_access_denied(self):
        script = base64.b64decode(JOBS.GO_PROTECTION_CHECK.split()[-1]).decode("utf-16le")
        _, separator, probe = script.partition("foreach ($path in ")
        self.assertTrue(separator, "Go qualification must probe existing files, not just directories")
        self.assertEqual(re.findall(r"'([^']+)'", probe.splitlines()[0]), [
            r"C:\Go\bin\go.exe", r"C:\Go\bin\gofmt.exe",
            r"C:\Go\pkg\tool\windows_amd64\compile.exe", r"C:\Go\src\fmt\print.go",
        ])
        self.assertIn('if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Go install file is missing: $path" }', probe)
        self.assertIn("try { $file = [IO.File]::Open($path, [IO.FileMode]::Open, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite) }", probe)
        self.assertRegex(probe, r"catch \{\s+if \(\$_\.Exception\.GetBaseException\(\) -is \[UnauthorizedAccessException\]\) \{ continue \}\s+throw\s+\}")
        self.assertIn('$file.Dispose()\n    throw "Go install file is writable: $path"', probe)
        self.assertEqual(re.findall(r"\$file\.(\w+)\(", probe), ["Dispose"])
        self.assertNotIn("[IO.File]::Delete(", probe)
        self.assertLess(len(JOBS.GO_PROTECTION_CHECK), 8000)

    def test_go_env_check_avoids_bash_4_case_conversion(self):
        self.assertNotRegex(JOBS.GO_CHECK, r"\$\{go_env[,^]")

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash Go check")
    def test_go_check_rejects_wrong_native_environment_and_failed_steps(self):
        stubs = r"""
go() {
    test "$FAIL_AT" != "$1" || return 7
    case "$*" in
        version) printf '%s\n' "$GO_VERSION" ;;
        'env GOROOT GOPATH GOCACHE GOMODCACHE GOTOOLCHAIN') printf '%s\n' "$GO_ENV_REPORT" ;;
        'build -o motor-go-probe.exe .')
            grep -Fxq 'go 1.27.5' go.mod && grep -Fxq 'import "strings"' main.go &&
            printf '%s\n' '#!/bin/sh' 'printf "MOTOR\n"' > motor-go-probe.exe && chmod +x motor-go-probe.exe ;;
        'test -count=1 .') grep -Fq 'func TestGreeting(' main_test.go ;;
        *) return 99 ;;
    esac
}
gofmt() {
    test "$FAIL_AT" != gofmt && test "$*" = '-w main.go main_test.go' &&
    printf '%s\n' 'func greeting() string { return strings.ToUpper("motor") }' >> main.go
}
pwsh() {
    test "$#" -eq 4 && test "$1 $2 $3" = '-NoProfile -NonInteractive -EncodedCommand' &&
    test -n "$4" && test "$FAIL_AT" != protection
}
"""
        version = "go version go1.27.5 windows/amd64"
        native = "\n".join((r"C:\Go", r"C:\t\.go", r"C:\t\.go\build", r"C:\t\.go\pkg\mod", "local"))
        for reported, variables, failure, passes in (
            (version, native, "", True), (version + "\r", native.replace("\n", "\r\n") + "\r", "", True),
            (version, native.lower(), "", True), (version, native.upper(), "", True),
            (version.replace("1.27.5", "1.27.50"), native, "", False),
            (version.replace("windows/amd64", "windows/arm64"), native, "", False),
            (version, native.replace(r"C:\Go", r"C:\unexpected\Go"), "", False),
            (version, native.replace("\\.go\n", "\\other\n"), "", False),
            (version, native.replace(r"C:\t\.go\build", r"C:\unexpected\build"), "", False),
            (version, native.replace(r"\pkg\mod", r"\pkg\*"), "", False),
            (version, native.replace("local", "auto"), "", False),
            (version, native + "\nextra", "", False),
            *((version, native, step, False) for step in ("version", "env", "protection", "gofmt", "build", "test")),
        ):
            with self.subTest(reported=reported, variables=variables, failure=failure):
                environment = dict(os.environ, BASH_COMPAT="3.2", GO_VERSION=reported, GO_ENV_REPORT=variables, FAIL_AT=failure, GOTOOLCHAIN="local",
                                   GOPATH=r"C:\t\.go", GOCACHE=r"C:\t\.go\build", GOMODCACHE=r"C:\t\.go\pkg\mod")
                result = subprocess.run(["bash", "-c", stubs + JOBS.GO_CHECK], cwd=self.root,
                                        capture_output=True, text=True, env=environment)
                self.assertEqual(result.returncode == 0, passes, result.stdout + result.stderr)
                self.assertEqual(list(self.root.glob(".motor-go.*")), [])

    def test_real_jobs_check_the_configured_processors_even_with_a_custom_gate(self):
        source = (HERE / "qualify-jobs.py").read_text()
        self.assertIn('date -u +%s; " + parallelism_check(vm_processors, vm_memory_mib) + " || exit $?; " + ', source)
        qualification = (HERE / "qualify.ps1").read_text()
        self.assertIn('$vmProcessors = Get-RunnerVmProcessors $vmConfig', qualification)
        self.assertIn('--vm-processors $vmProcessors --vm-memory-mib $memoryMiB\n', qualification)
        # The VM that tries to reach another guest keeps its fixed small size.
        self.assertIn('if ($id -eq $attacker) { Set-VM -Name "motor-ally-$id" -ProcessorCount 2;', qualification)

    def test_full_qualification_requires_the_configured_vm_size(self):
        evidence = self.root / "full"
        with patch.object(JOBS, "run") as full, patch("sys.stderr", io.StringIO()) as errors:
            with self.assertRaises(SystemExit):
                JOBS.main(["--root", str(self.root), "--evidence", str(evidence), "--vm-processors", "8"])
            self.assertIn("requires --vm-processors and --vm-memory-mib", errors.getvalue())
            full.assert_not_called()
            JOBS.main(["--root", str(self.root), "--evidence", str(evidence), "--vm-processors", "8", "--vm-memory-mib", "12288"])
        self.assertEqual(full.call_args.args[-2:], (8, 12288))

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash processor guard")
    def test_parallelism_check_rejects_wrong_processors_and_defaults(self):
        for configured, memory, guest, defaults, passes in (
                (8, 12288, "8\r", (8, 8, 8), True), (8, 8192, "8", (5, 5, 5), True),
                (4, 8192, "4", (4, 4, 4), True), (16, 12288, "16", (8, 8, 8), True),
                (8, 12288, "4", (8, 8, 8), False), (8, 12288, "", (8, 8, 8), False),
                (8, 12288, "8", (4, 8, 8), False), (8, 12288, "8", (8, 4, 8), False),
                (8, 12288, "8", (8, 8, 4), False), (8, 12288, "8", ("", "", ""), False)):
            with self.subTest(configured=configured, memory=memory, guest=guest, defaults=defaults):
                environment = dict(os.environ, **dict(zip(
                    ("CARGO_BUILD_JOBS", "RUST_TEST_THREADS", "NEXTEST_TEST_THREADS"), map(str, defaults))))
                environment["GOMAXPROCS"] = str(configured)
                command = f"pwsh() {{ printf '%s\n' '{guest}'; }}; " + JOBS.parallelism_check(configured, memory)
                result = subprocess.run(["bash", "-c", command], capture_output=True, text=True, env=environment)
                self.assertEqual(result.returncode == 0, passes, result.stdout + result.stderr)

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash processor guard")
    def test_go_processor_check_rejects_the_memory_limited_cargo_count(self):
        environment = dict(os.environ, CARGO_BUILD_JOBS="5", RUST_TEST_THREADS="5", NEXTEST_TEST_THREADS="5",
                           GOMAXPROCS="5")
        command = "pwsh() { printf '8\\n'; }; " + JOBS.parallelism_check(8, 8192)
        result = subprocess.run(["bash", "-c", command], capture_output=True, text=True, env=environment)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash version guard")
    def test_bun_version_check_rejects_wrong_missing_and_failed_bun(self):
        for version, code in (("1.4.4", 0), ("1.4.4\r", 0), ("1.4.1", 0), ("1.4.2", 0), ("1.4.40", 0), ("", 127), ("1.4.4", 1)):
            with self.subTest(version=version, code=code):
                command = f"bun() {{ printf '%s\\n' '{version}'; return {code}; }}; " + JOBS.BUN_VERSION_CHECK
                result = subprocess.run(["bash", "-c", command], capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, version.rstrip("\r") == "1.4.4" and code == 0, result.stderr)

    def test_real_jobs_check_nextest_even_with_a_custom_gate(self):
        source = (HERE / "qualify-jobs.py").read_text()
        self.assertIn('+ NEXTEST_VERSION_CHECK + " || exit $?; " + ', source)

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash version guard")
    def test_nextest_version_check_rejects_wrong_missing_and_failed_nextest(self):
        expected = "cargo-nextest 0.9.152 (26ebeda79 2026-11-13)"
        for version, code, passes in ((expected, 0, True), (expected + "\r", 0, True),
                                      (expected.replace("0.9.152", "0.9.151"), 0, False),
                                      (expected.replace("0.9.152", "0.9.1520"), 0, False),
                                      ("", 127, False), (expected, 1, False)):
            with self.subTest(version=version, code=code):
                command = f"cargo() {{ test \"$*\" = 'nextest --version' || return 1; printf '%s\\n' '{version}'; return {code}; }}; " + JOBS.NEXTEST_VERSION_CHECK
                result = subprocess.run(["bash", "-c", command], capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, passes, result.stderr)
                if passes:
                    self.assertIn(expected, result.stdout)

    def test_real_jobs_check_python_even_with_a_custom_gate(self):
        source = (HERE / "qualify-jobs.py").read_text()
        self.assertIn('+ PYTHON_CHECK + " || exit $?; " + ', source)

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash Python check")
    def test_python_check_rejects_wrong_missing_failed_and_incomplete_stdlib(self):
        for version3, version, code, smoke, passes in (
            ("Python 3.14.8", "Python 3.14.8", 0, 0, True),
            ("Python 3.14.8\r", "Python 3.14.8\r", 0, 0, True),
            ("Python 3.13.17", "Python 3.14.8", 0, 0, False),
            ("Python 3.14.7", "Python 3.14.8", 0, 0, False),
            ("Python 3.14.80", "Python 3.14.8", 0, 0, False),
            ("Python 3.14.8", "Python 3.13.17", 0, 0, False),
            ("Python 3.14.8", "Python 3.14.7", 0, 0, False),
            ("Python 3.14.8", "", 0, 0, False),
            ("", "Python 3.14.8", 127, 0, False),
            ("Python 3.14.8", "Python 3.14.8", 1, 0, False),
            ("Python 3.14.8", "Python 3.14.8", 0, 1, False),
        ):
            with self.subTest(version3=version3, version=version, code=code, smoke=smoke):
                command = (
                    "python3() { if test \"$*\" = --version; then "
                    f"printf '%s\\n' '{version3}'; return {code}; fi; "
                    "test \"$#\" -eq 2 && test \"$1\" = -c && "
                    "test \"$2\" = 'import json, hashlib, subprocess, tomllib, compression.zstd' || return 99; "
                    f"return {smoke}; }}; "
                    f"python() {{ test \"$*\" = --version || return 99; printf '%s\\n' '{version}'; }}; "
                ) + JOBS.PYTHON_CHECK
                result = subprocess.run(["bash", "-c", command], capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, passes, result.stderr)
                if passes:
                    self.assertIn("Python 3.14.8", result.stdout)

    def test_real_jobs_check_llvm_even_with_a_custom_gate(self):
        source = (HERE / "qualify-jobs.py").read_text()
        self.assertIn('+ LLVM_CHECK + " || exit $?; " + ', source)

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash LLVM check")
    def test_llvm_check_rejects_wrong_missing_failed_and_incomplete_tools(self):
        for version, code, path, dll, passes in (
            ("clang version 21.1.8", 0, r"C:\Program Files\LLVM\bin", 0, True),
            ("clang version 21.1.8\r\nTarget: x86_64-pc-windows-msvc\r", 0, r"C:\Program Files\LLVM\bin", 0, True),
            ("clang version 21.1.7", 0, r"C:\Program Files\LLVM\bin", 0, False),
            ("clang version 21.1.80", 0, r"C:\Program Files\LLVM\bin", 0, False),
            ("", 127, r"C:\Program Files\LLVM\bin", 0, False),
            ("clang version 21.1.8", 1, r"C:\Program Files\LLVM\bin", 0, False),
            ("clang version 21.1.8", 0, "", 0, False),
            ("clang version 21.1.8", 0, r"C:\other", 0, False),
            ("clang version 21.1.8", 0, r"C:\Program Files\LLVM\bin", 1, False),
        ):
            with self.subTest(version=version, code=code, path=path, dll=dll):
                command = (
                    "clang() { test \"$*\" = --version || return 99; "
                    f"printf '%s\\n' '{version}'; return {code}; }}; "
                    "test() { if builtin test \"$1\" = -f; then "
                    "builtin test \"$2\" = '/c/Program Files/LLVM/bin/libclang.dll' || return 99; "
                    f"return {dll}; fi; builtin test \"$@\"; }}; "
                    f"LIBCLANG_PATH='{path}'; "
                ) + JOBS.LLVM_CHECK
                result = subprocess.run(["bash", "-c", command], capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, passes, result.stderr)
                if passes:
                    self.assertIn("clang version 21.1.8", result.stdout)

    def test_real_jobs_check_nats_and_stable_even_with_a_custom_gate(self):
        source = (HERE / "qualify-jobs.py").read_text()
        self.assertIn('+ NATS_VERSION_CHECK + " || exit $?; " + ', source)
        self.assertIn('+ STABLE_VERSION_CHECK + " || exit $?; " + ', source)

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash NATS check")
    def test_nats_version_check_rejects_wrong_missing_and_failed_tools(self):
        for version, code, passes in (
            ("nats-server: v2.15.0", 0, True),
            ("nats-server: v2.15.0\r", 0, True),
            ("nats-server: v2.14.0", 0, False),
            ("nats-server: v2.15.00", 0, False),
            ("", 127, False),
            ("nats-server: v2.15.0", 1, False),
        ):
            with self.subTest(version=version, code=code):
                command = (
                    "nats-server() { test \"$*\" = --version || return 99; "
                    f"printf '%s\\n' '{version}'; return {code}; }}; "
                ) + JOBS.NATS_VERSION_CHECK
                result = subprocess.run(["bash", "-c", command], capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, passes, result.stderr)
                if passes:
                    self.assertIn("nats-server: v2.15.0", result.stdout)

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash stable check")
    def test_stable_version_check_rejects_wrong_missing_and_failed_tools(self):
        for version, code, passes in (
            ("rustc 1.99.0 (abc123 2026-09-01)", 0, True),
            ("rustc 1.99.0 (abc123 2026-09-01)\r", 0, True),
            ("rustc 1.98.0 (old)", 0, False),
            ("rustc 1.99.00 (wrong)", 0, False),
            ("rustc 1.99.0-nightly (wrong)", 0, False),
            ("", 127, False),
            ("rustc 1.99.0 (abc123 2026-09-01)", 1, False),
        ):
            with self.subTest(version=version, code=code):
                command = (
                    "rustc() { test \"$*\" = '+stable --version' || return 99; "
                    f"printf '%s\\n' '{version}'; return {code}; }}; "
                ) + JOBS.STABLE_VERSION_CHECK
                result = subprocess.run(["bash", "-c", command], capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, passes, result.stderr)
                if passes:
                    self.assertIn("rustc 1.99.0 ", result.stdout)

    def test_real_jobs_check_numbered_and_checkout_pinned_rust_even_with_a_custom_gate(self):
        source = (HERE / "qualify-jobs.py").read_text().split("def run(root, runner, evidence, gate, vm_processors, vm_memory_mib):", 1)[1]
        self.assertIn('+ RUNE_TOOLCHAIN_CHECK + " || exit $?; " + ', source)
        self.assertIn('+ RUST_1100_VERSION_CHECK + " || exit $?; " + ', source)
        self.assertIn('+ PINNED_TOOLCHAIN_CHECK + " || exit $?; " + ', source)
        self.assertIn('command = "export RUSTUP_AUTO_INSTALL=0; ', source)

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash Rust checks")
    def test_rune_toolchain_check_requires_msvc_rustc_clippy_rustfmt_and_wasm(self):
        shell_tools = r"""
            rustc() {
                test "$*" = '+1.99.1-x86_64-pc-windows-msvc --version' || return 99
                test "$missing" != rustc || return 127
                if [ "$missing" = commit ]; then
                    printf 'rustc 1.99.1 (wrong 2026-10-13)\r\n'
                else
                    printf 'rustc 1.99.1 (58cf8f9c3 2026-10-13)\r\n'
                fi
            }
            cargo() {
                test "$1" = '+1.99.1-x86_64-pc-windows-msvc' || return 99
                shift
                case "$*" in
                    '--version') test "$missing" != cargo;;
                    'clippy --version') test "$missing" != clippy;;
                    'fmt --version') test "$missing" != rustfmt;;
                    *) return 99;;
                esac
            }
            rustup() {
                test "$*" = 'target list --installed --toolchain 1.99.1-x86_64-pc-windows-msvc' || return 99
                printf 'x86_64-pc-windows-msvc\r\n'
                if [ "$missing" = wasm ]; then
                    printf 'wasm32-unknown-unknown-extra\r\n'
                else
                    printf 'wasm32-unknown-unknown\r\n'
                fi
                test "$missing" != inventory
            }
        """
        for missing in ("", "rustc", "commit", "cargo", "clippy", "rustfmt", "wasm", "inventory"):
            with self.subTest(missing=missing):
                command = f"missing='{missing}'; " + shell_tools + JOBS.RUNE_TOOLCHAIN_CHECK
                result = subprocess.run(["bash", "-c", command], capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, not missing, result.stderr)

    @unittest.skipUnless(shutil.which("bash"), "requires Bash for the Git Bash Rust checks")
    def test_numbered_and_pinned_rust_checks_reject_wrong_missing_and_failed_tools(self):
        cargo = "cargo 1.100.0 (3acc79c0c 2026-11-05)"
        rustc = "rustc 1.100.0 (0ef1bc386 2026-11-09)"
        for check, arguments in ((JOBS.RUST_1100_VERSION_CHECK, '+1.100.0 --version'),
                                 (JOBS.PINNED_TOOLCHAIN_CHECK, '--version')):
            for cargo_version, rustc_version, cargo_code, rustc_code, passes in (
                (cargo, rustc, 0, 0, True),
                (cargo + "\r", rustc + "\r", 0, 0, True),
                (cargo.replace("1.100.0", "1.99.0"), rustc, 0, 0, False),
                (cargo, rustc.replace("1.100.0", "1.99.0"), 0, 0, False),
                (cargo.replace("1.100.0", "1.100.00"), rustc, 0, 0, False),
                (cargo, rustc.replace("1.100.0", "1.100.00"), 0, 0, False),
                (cargo, rustc.replace("1.100.0", "1.100.0-nightly"), 0, 0, False),
                (cargo.replace("3acc79c0c", "wronghash"), rustc, 0, 0, False),
                (cargo, rustc.replace("0ef1bc386", "wronghash"), 0, 0, False),
                ("", rustc, 127, 0, False),
                (cargo, "", 0, 127, False),
                (cargo, rustc, 1, 0, False),
                (cargo, rustc, 0, 1, False),
            ):
                with self.subTest(arguments=arguments, cargo=cargo_version, rustc=rustc_version,
                                  cargo_code=cargo_code, rustc_code=rustc_code):
                    command = (
                        f"cargo() {{ test \"$*\" = '{arguments}' || return 99; "
                        f"printf '%s\\n' '{cargo_version}'; return {cargo_code}; }}; "
                        f"rustc() {{ test \"$*\" = '{arguments}' || return 99; "
                        f"printf '%s\\n' '{rustc_version}'; return {rustc_code}; }}; "
                    ) + check
                    result = subprocess.run(["bash", "-c", command], capture_output=True, text=True)
                    self.assertEqual(result.returncode == 0, passes, result.stderr)
                    if passes:
                        self.assertIn(cargo, result.stdout)
                        self.assertIn(rustc, result.stdout)

    def test_real_gate_fixture_commits_offline_rust_1100_pin(self):
        def git(repo, *args):
            return subprocess.check_output(["git", "-C", str(repo), *args], stderr=subprocess.STDOUT).decode().strip()

        repo = self.root / "pinned-fixture"
        with patch.object(JOBS, "git", side_effect=git):
            commit, _ = JOBS.fixture(repo)
        self.assertEqual(git(repo, "show", commit + ":rust-toolchain.toml"),
                         '[toolchain]\nchannel = "1.100.0"')

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.log = self.root / "bridge.log"
        self.runner = self.root / "bin/motor-runner.exe"
        self.bridges: list[Bridge] = []

    def spawn(self, *args, **kwargs):
        bridge = self.bridges.pop(0)
        kwargs["stderr"].write(bridge.diagnostic)
        kwargs["stderr"].flush()
        bridge.log = kwargs["stderr"]
        return bridge

    def test_service_status_queries_scm_not_pipe_presence(self):
        response = subprocess.CompletedProcess([], 0, "Running\r\n", "")
        with patch.object(JOBS.subprocess, "run", return_value=response) as run:
            self.assertEqual(JOBS.runner_service_status(), "Running")
        assert run.call_args is not None
        command = run.call_args.args[0]
        self.assertIn("Get-Service -Name MotorRunner", command[-1])
        self.assertEqual(run.call_args.kwargs["timeout"], 10)

    def test_ready_status_requires_a_matching_guest_agent_identity(self):
        ready = dict(health=dict(windows_guest_agent=dict(ready=True, parent_agent_sha256="A" * 64, release_agent_sha256="A" * 64)))
        self.assertTrue(JOBS.require_windows_guest_agent_ready(ready)["ready"])
        mismatch = "windows_guest_agent_mismatch parent_agent_sha256=" + "B" * 64 + " release_agent_sha256=" + "A" * 64
        with self.assertRaisesRegex(JOBS.RunnerBridgeRefused, mismatch):
            JOBS.require_windows_guest_agent_ready(dict(health=dict(windows_guest_agent=dict(ready=False, detail=mismatch))))
        with self.assertRaisesRegex(JOBS.RunnerBridgeRefused, "identity status missing"):
            JOBS.require_windows_guest_agent_ready(dict(health={}))

    def test_service_status_query_failure_is_explicit(self):
        response = subprocess.CompletedProcess([], 1, "", "service not installed")
        with patch.object(JOBS.subprocess, "run", return_value=response):
            with self.assertRaisesRegex(RuntimeError, "cannot query runner service MotorRunner.*service not installed"):
                JOBS.runner_service_status()

    def test_stopped_service_fails_before_bridge_launch(self):
        with patch.object(JOBS, "runner_service_status", return_value="Stopped"), patch.object(JOBS.subprocess, "Popen") as launch:
            with self.assertRaisesRegex(JOBS.RunnerBridgeUnavailable, "runner service not running.*Stopped"):
                JOBS.Channel(self.runner, self.root, self.log)
        launch.assert_not_called()

    def test_channel_eof_reports_stopped_service_and_bridge_log(self):
        bridge = Bridge(diagnostic=b'Error: Os { code: 2, kind: NotFound }')
        self.bridges = [bridge]
        with patch.object(JOBS, "runner_service_status", side_effect=["Running", "Stopped"]), patch.object(JOBS.subprocess, "Popen", side_effect=self.spawn):
            with self.assertRaisesRegex(JOBS.RunnerBridgeUnavailable, "runner service not running.*Stopped.*runner bridge closed.*code: 2"):
                JOBS.Channel(self.runner, self.root, self.log)
        self.assertTrue(bridge.reaped)
        assert bridge.log is not None
        self.assertTrue(bridge.log.closed)

    def test_channel_rejects_wrong_hello_version_and_reaps_bridge(self):
        bridge = Bridge(hello(version=2), running=True)
        self.bridges = [bridge]
        channel = None
        try:
            with patch.object(JOBS, "runner_service_status", return_value="Running"), patch.object(JOBS.subprocess, "Popen", side_effect=self.spawn):
                with self.assertRaisesRegex(RuntimeError, "wrong runner Hello version/platform"):
                    channel = JOBS.Channel(self.runner, self.root, self.log)
        finally:
            if channel is not None:
                channel.close()
        self.assertTrue(bridge.reaped)
        assert bridge.log is not None
        self.assertTrue(bridge.log.closed)

    def test_channel_rejects_wrong_platform(self):
        bridge = Bridge(hello(platform="linux"), running=True)
        self.bridges = [bridge]
        with patch.object(JOBS, "runner_service_status", return_value="Running"), patch.object(JOBS.subprocess, "Popen", side_effect=self.spawn):
            with self.assertRaisesRegex(RuntimeError, "wrong runner Hello version/platform"):
                JOBS.Channel(self.runner, self.root, self.log)
        self.assertTrue(bridge.reaped)

    def test_channel_close_reaps_a_hung_bridge(self):
        bridge = Bridge(hello(), running=True, hung=True)
        self.bridges = [bridge]
        with patch.object(JOBS, "runner_service_status", return_value="Running"), patch.object(JOBS.subprocess, "Popen", side_effect=self.spawn):
            channel = JOBS.Channel(self.runner, self.root, self.log)
            channel.close()
        self.assertTrue(bridge.killed)
        self.assertTrue(bridge.reaped)

    def test_hello_queue_timeout_is_bounded_and_explicit(self):
        channel = JOBS.Channel.__new__(JOBS.Channel)
        channel.messages = Mock()
        channel.messages.get.side_effect = queue.Empty
        with self.assertRaisesRegex(TimeoutError, "runner did not deliver hello within 2 seconds"):
            channel.until("hello", timeout=2)

    @contextlib.contextmanager
    def readiness_environment(self, states: Union[str, list[str]] = "Running"):
        clock = Clock()
        status = Mock(return_value=states) if isinstance(states, str) else Mock(side_effect=states)
        output = io.StringIO()
        with patch.object(JOBS, "runner_service_status", status), patch.object(JOBS.subprocess, "Popen", side_effect=self.spawn) as launch, patch.object(JOBS.time, "monotonic", clock.monotonic), patch.object(JOBS.time, "sleep", clock.sleep), contextlib.redirect_stdout(output):
            yield clock, launch, output

    def test_running_service_waits_past_missing_pipe_for_real_hello(self):
        missing = Bridge(diagnostic=b'Error: Os { code: 2, kind: NotFound }')
        serving = Bridge(hello(), running=True)
        self.bridges = [missing, serving]
        with self.readiness_environment() as (_, launch, output):
            JOBS.wait_for_service_ready(self.root, self.runner, self.root, timeout=10)
        self.assertEqual(launch.call_count, 2)
        evidence = json.loads((self.root / "service-readiness.json").read_text())
        self.assertTrue(evidence["ready"])
        self.assertIn("NotFound", evidence["observations"][0]["bridge_error"])
        self.assertTrue(evidence["observations"][1]["hello_validated"])
        self.assertIn("parent-verification-complete windows-protocol-hello", output.getvalue())
        self.assertTrue(all(bridge.reaped and bridge.log is not None and bridge.log.closed for bridge in (missing, serving)))

    def test_bridge_exiting_before_hello_is_retried_not_fatal(self):
        # The service reports Running before its pipe exists, so the bridge
        # exits at once; on Windows both the hello write and the close-time
        # flush of the unread frame then fail with EINVAL.
        class DeadPipe(io.BytesIO):
            def flush(self):
                raise OSError(22, "Invalid argument")

            def close(self):
                try:
                    self.flush()
                finally:
                    super().close()

        exited = Bridge(diagnostic=b'Error: Os { code: 2, kind: NotFound }')
        exited.stdin = DeadPipe()
        serving = Bridge(hello(), running=True)
        self.bridges = [exited, serving]
        with self.readiness_environment() as (_, launch, _):
            JOBS.wait_for_service_ready(self.root, self.runner, self.root, timeout=10)
        self.assertEqual(launch.call_count, 2)
        evidence = json.loads((self.root / "service-readiness.json").read_text())
        self.assertTrue(evidence["ready"])
        self.assertIn("Invalid argument", evidence["observations"][0]["bridge_error"])
        assert exited.log is not None
        self.assertTrue(exited.log.closed)

    def test_start_pending_is_not_readiness(self):
        serving = Bridge(hello(), running=True)
        self.bridges = [serving]
        with self.readiness_environment(["StartPending", "Running", "Running"]) as (clock, launch, _):
            JOBS.wait_for_service_ready(self.root, self.runner, self.root, timeout=10)
        self.assertEqual(launch.call_count, 1)
        self.assertGreaterEqual(clock.now, 0.5)
        evidence = json.loads((self.root / "service-readiness.json").read_text())
        self.assertNotIn("hello_validated", evidence["observations"][0])
        self.assertTrue(evidence["ready"])

    def test_guest_agent_mismatch_fails_readiness_before_jobs(self):
        detail = "windows_guest_agent_mismatch parent_agent_sha256=" + "B" * 64 + " release_agent_sha256=" + "A" * 64
        mismatch = Bridge(hello(agent_ready=False, agent_detail=detail), running=True)
        self.bridges = [mismatch]
        with self.readiness_environment() as (_, launch, output):
            with self.assertRaisesRegex(JOBS.RunnerBridgeRefused, "Windows guest agent not ready.*windows_guest_agent_mismatch"):
                JOBS.wait_for_service_ready(self.root, self.runner, self.root, timeout=10)
        self.assertEqual(launch.call_count, 1)
        evidence = json.loads((self.root / "service-readiness.json").read_text())
        self.assertFalse(evidence["ready"])
        self.assertIn("parent_agent_sha256=" + "B" * 64, evidence["failure"])
        self.assertIn("release_agent_sha256=" + "A" * 64, evidence["failure"])
        self.assertNotIn("PASS", output.getvalue())
        self.assertTrue(mismatch.reaped)

    def test_stop_during_startup_is_clear_and_retained(self):
        with self.readiness_environment(["StartPending", "Stopped"]) as (_, launch, _):
            with self.assertRaisesRegex(JOBS.RunnerBridgeUnavailable, "runner service not running.*Stopped"):
                JOBS.wait_for_service_ready(self.root, self.runner, self.root, timeout=10)
        launch.assert_not_called()
        evidence = json.loads((self.root / "service-readiness.json").read_text())
        self.assertFalse(evidence["ready"])
        self.assertIn("Stopped", evidence["failure"])

    def test_running_without_valid_hello_times_out(self):
        missing = [Bridge(diagnostic=b"pipe NotFound") for _ in range(2)]
        self.bridges = missing.copy()
        with self.readiness_environment() as (clock, launch, output):
            with self.assertRaisesRegex(TimeoutError, "did not provide a valid Windows Hello within 1 seconds"):
                JOBS.wait_for_service_ready(self.root, self.runner, self.root, timeout=1)
        self.assertEqual(launch.call_count, 2)
        self.assertEqual(clock.now, 1)
        evidence = json.loads((self.root / "service-readiness.json").read_text())
        self.assertFalse(evidence["ready"])
        self.assertEqual(len(evidence["observations"]), 2)
        self.assertNotIn("PASS", output.getvalue())
        self.assertTrue(all(bridge.reaped for bridge in missing))

    def test_non_service_pipe_refusal_is_not_retried_as_startup(self):
        refused = Bridge(diagnostic=b"local pipe is not owned by the running MotorRunner service")
        self.bridges = [refused]
        with self.readiness_environment() as (_, launch, output):
            with self.assertRaisesRegex(JOBS.RunnerBridgeRefused, "refused a non-service pipe"):
                JOBS.wait_for_service_ready(self.root, self.runner, self.root, timeout=10)
        self.assertEqual(launch.call_count, 1)
        self.assertTrue(refused.reaped)
        self.assertNotIn("PASS", output.getvalue())

    def test_wrong_platform_is_not_retried_as_startup(self):
        wrong = Bridge(hello(platform="linux"), running=True)
        self.bridges = [wrong]
        with self.readiness_environment() as (_, launch, _):
            with self.assertRaisesRegex(RuntimeError, "wrong runner Hello version/platform"):
                JOBS.wait_for_service_ready(self.root, self.runner, self.root, timeout=10)
        self.assertEqual(launch.call_count, 1)
        self.assertTrue(wrong.reaped)

    def test_stopped_service_fails_before_creating_job_fixture(self):
        with patch.object(JOBS, "runner_service_status", return_value="Stopped"), patch.object(JOBS, "fixture") as create:
            with self.assertRaisesRegex(JOBS.RunnerBridgeUnavailable, "runner service not running"):
                JOBS.run(self.root, self.runner, self.root, "cargo test", 8, 12288)
        create.assert_not_called()

    def test_qualification_waits_for_service_protocol_before_real_jobs(self):
        script = (HERE / "qualify.ps1").read_text()
        start = script.rindex("Start-Service MotorRunner\n")
        wait = script.index("Wait-RunnerQualificationService\n", start)
        jobs = script.index('& $Python "$Root\\bin\\qualify-jobs.py"', start)
        self.assertLess(start, wait)
        self.assertLess(wait, jobs)
        barrier = script.split("function Wait-RunnerQualificationService {", 1)[1].split("function Copy-QualificationEvidence", 1)[0]
        self.assertIn("'--wait-ready'", barrier)
        self.assertIn("WaitForExit(180000)", barrier)
        self.assertIn("$result.exitCode -ne 0", barrier)

    def test_readiness_cli_does_not_submit_real_jobs(self):
        evidence = self.root / "ready-only"
        with patch.object(JOBS, "wait_for_service_ready") as ready, patch.object(JOBS, "run") as real_jobs:
            JOBS.main(["--root", str(self.root), "--evidence", str(evidence), "--wait-ready"])
        ready.assert_called_once_with(self.root, self.runner, evidence)
        real_jobs.assert_not_called()

    def test_gate_success_is_the_windows_exit_outcome(self):
        # The live Ally gate exited 0 and reported windows_exit; a Unix exit
        # check refused it.
        JOBS.require_gate_success({"outcome": {"type": "windows_exit", "code": 0}})
        for outcome in ({"type": "windows_exit", "code": 1}, {"type": "exit", "code": 0}, None):
            with self.assertRaisesRegex(RuntimeError, "gate failed"):
                JOBS.require_gate_success({"outcome": outcome})

    def test_hyperv_qualification_runs_all_four_return_cases(self):
        names = [case[0] for case in JOBS.RETURN_QUALIFICATION_CASES]
        self.assertEqual(names, ["requested-return-exact-bytes", "requested-return-junction-refused",
                                 "requested-return-ads-refused", "no-requested-returns-preserves-changed-source"])
        ads = next(case for case in JOBS.RETURN_QUALIFICATION_CASES if case[0] == "requested-return-ads-refused")
        for witness in ("Set-Content -LiteralPath 'file.txt' -Stream 'hidden'", "Get-Item -LiteralPath 'file.txt' -Stream 'hidden'"):
            self.assertIn(witness, ads[1])
        run_source = (HERE / "qualify-jobs.py").read_text().split("def run(root, runner, evidence, gate, vm_processors, vm_memory_mib):", 1)[1]
        self.assertLess(run_source.index("qualify_return_cases(root, runner, evidence)"), run_source.index("for iteration in range(5)"))
        self.assertEqual(JOBS.RETURN_QUALIFICATION_BYTES, b"motor requested return qualification")

    def return_frames(self, job="job", path="/qualification/file.bin", cause=None) -> list[dict[str, Any]]:
        if cause is not None:
            return [dict(type="return_manifest", job_id=job, seq=1, cap_bytes=4096, total_bytes=0,
                         files=[dict(path=path, cause=cause, size=0, chunks=0)])]
        data = b"motor requested return qualification"
        # Shaped like the runner's real frames, which state each entry's chunk count.
        return [dict(type="return_chunk", job_id=job, seq=1, path_index=0, offset=0, data=base64.b64encode(data).decode()),
                dict(type="return_manifest", job_id=job, seq=2, cap_bytes=4096, total_bytes=len(data),
                     files=[dict(path=path, size=len(data), sha256=JOBS.hashlib.sha256(data).hexdigest(), chunks=1)])]

    def test_return_checker_requires_exact_bytes_and_sha256(self):
        JOBS.check_requested_return(self.return_frames(), "job", "/qualification/file.bin", None)
        for bad in ("bytes", "digest", "offset", "job", "path", "after-manifest", "chunk-count", "no-chunk-count"):
            frames = self.return_frames()
            if bad == "chunk-count":
                frames[1]["files"][0]["chunks"] = 2
            elif bad == "no-chunk-count":
                del frames[1]["files"][0]["chunks"]
            elif bad == "bytes":
                frames[0]["data"] = base64.b64encode(b"wrong bytes").decode()
            elif bad == "digest":
                frames[1]["files"][0]["sha256"] = "0" * 64
            elif bad == "offset":
                frames[0]["offset"] = 1
            elif bad == "job":
                frames[0]["job_id"] = "another-job"
            elif bad == "path":
                frames[1]["files"][0]["path"] = "/another/file"
            else:
                frames.reverse()
            with self.subTest(bad=bad), self.assertRaises(RuntimeError):
                JOBS.check_requested_return(frames, "job", "/qualification/file.bin", None)

    def test_escape_checker_refuses_any_chunks_and_requires_typed_cause(self):
        for path in ("/qualification/return-junction/win.ini", "/qualification/file.txt:hidden"):
            JOBS.check_requested_return(self.return_frames(path=path, cause="escape"), "job", path, "escape")
            for bad in ("bytes", "cause", "inline-data"):
                frames = self.return_frames(path=path, cause="escape")
                if bad == "bytes":
                    frames.insert(0, dict(type="return_chunk", job_id="job", seq=0, path_index=0, offset=0, data="b3V0c2lkZQ=="))
                elif bad == "cause":
                    frames[0]["files"][0]["cause"] = "missing"
                else:
                    frames[0]["files"][0]["data"] = "b3V0c2lkZQ=="
                with self.subTest(path=path, bad=bad), self.assertRaises(RuntimeError):
                    JOBS.check_requested_return(frames, "job", path, "escape")

    def write_change_names(self, job, workspace, *files):
        directory = self.root / "state/ally/jobs" / job
        directory.mkdir(parents=True)
        (directory / "windows-changes.json").write_text(json.dumps([f"m{workspace}/{file}" for file in files]))
        return directory

    def test_no_requested_returns_requires_change_manifest_and_no_return_frames(self):
        directory = self.write_change_names("names", "/qualification/names", "changed-source.txt")
        JOBS.check_no_requested_returns(self.root, "names", "/qualification/names", [])
        with self.assertRaisesRegex(RuntimeError, "returned-file frames"):
            JOBS.check_no_requested_returns(self.root, "names", "/qualification/names", self.return_frames())
        (directory / "windows-changes.json").write_text("[]")
        with self.assertRaisesRegex(RuntimeError, "omitted"):
            JOBS.check_no_requested_returns(self.root, "names", "/qualification/names", [])

    def test_return_cases_submit_real_commands_paths_and_validate_received_frames(self):
        channels = []

        def channel(*_args):
            bridge = Mock()

            def until(kind, output=None, frames=None):
                if kind == "accepted":
                    return {}
                self.assertEqual(kind, "terminal")
                request = bridge.send.call_args_list[0].args[0]
                name = request["workspace_key"].rsplit("/", 1)[1]
                case = next(case for case in JOBS.RETURN_QUALIFICATION_CASES if case[0] == name)
                if case[2] is None:
                    self.write_change_names(request["job_id"], request["workspace_key"], "changed-source.txt")
                else:
                    assert frames is not None
                    frames.extend(self.return_frames(request["job_id"], request["return_paths"][0], case[3]))
                return dict(outcome=dict(type="windows_exit", code=0))

            bridge.until.side_effect = until
            channels.append(bridge)
            return bridge

        with patch.object(JOBS, "no_lockfile_fixture", return_value=("commit", "tree")), \
                patch.object(JOBS, "fixture_bundle", side_effect=lambda repo, bundle, commit: bundle.write_bytes(b"bundle")), \
                patch.object(JOBS, "Channel", side_effect=channel):
            JOBS.qualify_return_cases(self.root, self.runner, self.root)
        self.assertEqual(len(channels), 4)
        for bridge, case in zip(channels, JOBS.RETURN_QUALIFICATION_CASES):
            request = bridge.send.call_args_list[0].args[0]
            self.assertEqual(request["platform"], "windows")
            self.assertEqual(request["workspace_key"], f"/qualification/{case[0]}")
            script = base64.b64decode(request["command"].split("-EncodedCommand ", 1)[1]).decode("utf-16le")
            self.assertEqual(script, case[1])
            if case[2] is None:
                for field in ("return_paths", "return_chunked", "return_max_bytes"):
                    self.assertNotIn(field, request)
            else:
                self.assertEqual(request["return_paths"], [request["workspace_key"] + "/" + case[2]])
                self.assertIs(request["return_chunked"], True)
                self.assertEqual(request["return_max_bytes"], 4096)
            chunks = [call.args[0] for call in bridge.send.call_args_list[1:]]
            payload = b"".join(base64.b64decode(chunk["data"]) for chunk in chunks)
            self.assertEqual(payload, b"bundle")
            self.assertEqual(request["bundles"][0]["sha256"], JOBS.hashlib.sha256(payload).hexdigest())
            bridge.close.assert_called_once()

    def test_large_unrequested_change_reports_names_returns_small_file_and_reuses_checkout(self):
        calls = []

        def job(_root, _runner, _evidence, name, workspace, script, commit, tree, data, requested_path=None):
            self.assertEqual((commit, tree, data), ("commit", "tree", b"bundle"))
            calls.append(workspace)
            if name == "large-unrequested-change":
                self.assertIn("[IO.File]::WriteAllBytes('large-unrequested.bin',[byte[]]::new(24MB))", script)
                self.assertIn(r"WriteAllText('C:\t\large-change-marker','cache retained')", script)
                self.assertIn("exit 37", script)
                self.assertEqual(requested_path, f"{workspace}/changed-source.txt")
                assert requested_path is not None
                files = ["changed-source.txt", "large-unrequested.bin"]
                self.write_change_names("large", workspace, *files)
                return "large", dict(outcome=dict(type="windows_exit", code=37), workspace_changes=files), self.return_frames("large", requested_path)
            self.assertEqual(name, "large-change-cache-reuse")
            self.assertIn(r"ReadAllText('C:\t\large-change-marker') -cne 'cache retained'", script)
            self.assertIsNone(requested_path)
            return "next", dict(outcome=dict(type="windows_exit", code=0)), []

        with patch.object(JOBS, "run_collection_job", side_effect=job):
            JOBS.qualify_large_unrequested_change(self.root, self.runner, self.root, "commit", "tree", b"bundle")
        self.assertEqual(len(calls), 2)
        self.assertEqual(calls[0], calls[1])
        self.assertTrue((self.root / "return-manifest-large-unrequested-change.json").is_file())

    def test_return_case_without_manifest_fails_and_closes_bridge(self):
        channel = Mock()
        channel.until.return_value = dict(outcome=dict(type="windows_exit", code=0))
        with patch.object(JOBS, "no_lockfile_fixture", return_value=("commit", "tree")), \
                patch.object(JOBS, "fixture_bundle", side_effect=lambda repo, bundle, commit: bundle.write_bytes(b"bundle")), \
                patch.object(JOBS, "Channel", return_value=channel):
            with self.assertRaisesRegex(RuntimeError, "exactly one chunked manifest"):
                JOBS.qualify_return_cases(self.root, self.runner, self.root)
        channel.close.assert_called_once()

    def test_preparation_cases_submit_tagged_dependency_and_run_sh_only_snapshot(self):
        def git(repo, *args):
            return subprocess.check_output(["git", "-C", str(repo), *args], stderr=subprocess.STDOUT).decode().strip()

        channels = [Mock(), Mock()]
        for channel in channels:
            channel.until.return_value = {"outcome": {"type": "windows_exit", "code": 0}}
        with patch.object(JOBS, "git", side_effect=git), patch.object(JOBS, "Channel", side_effect=channels):
            JOBS.qualify_preparation_cases(self.root, self.runner, self.root)
        requests = [channel.send.call_args_list[0].args[0] for channel in channels]
        tagged, no_lock = requests
        self.assertIn("cargo build --offline --locked", tagged["command"])
        dep = tagged["git_dependencies"][0]
        self.assertEqual(dep["url"], JOBS.GIT_DEP_URL)
        # The runner uploads `bundles` then each dependency's bundle, and needs
        # consecutive indexes, so the dependency must not also be in `bundles`.
        uploads = tagged["bundles"] + [d["bundle"] for d in tagged["git_dependencies"]]
        self.assertEqual([u["index"] for u in uploads], list(range(len(uploads))))
        self.assertEqual(dep["bundle"]["repository"], JOBS.GIT_DEP_URL)
        dep_commit = dep["commits"][0]
        lock = (self.root / "git-tag-fixture/Cargo.lock").read_text()
        self.assertIn(f"git+{JOBS.GIT_DEP_URL}?tag=1.0.11#{dep_commit}", lock)
        self.assertEqual(git(self.root / "git-tag-dependency", "rev-parse", "1.0.11"), dep_commit)
        bundle = self.root / "git-tag-offline-dependency.bundle"
        self.assertEqual(git(self.root / "git-tag-dependency", "bundle", "list-heads", str(bundle)),
                         f"{dep_commit} refs/ck-motor/dep/{dep_commit}")
        for channel, request in zip(channels, requests):
            self.assertTrue(request["command"].startswith(JOBS.BUN_VERSION_CHECK + " || exit $?; "))
            chunks = [call.args[0] for call in channel.send.call_args_list[1:]]
            for manifest in request["bundles"] + [d["bundle"] for d in request["git_dependencies"]]:
                data = b"".join(JOBS.base64.b64decode(chunk["data"]) for chunk in chunks if chunk["index"] == manifest["index"])
                self.assertEqual(len(data), manifest["length"])
                self.assertEqual(JOBS.hashlib.sha256(data).hexdigest(), manifest["sha256"])
            channel.close.assert_called_once()
        self.assertIn("sh run.sh", no_lock["command"])
        self.assertEqual(no_lock["git_dependencies"], [])
        self.assertEqual(len(no_lock["bundles"]), 1)
        self.assertEqual(git(self.root / "no-lockfile-fixture", "ls-tree", "--name-only", "HEAD"), "run.sh")

    def test_preparation_case_rejects_nonzero_guest_exit(self):
        channel = Mock()
        channel.until.return_value = {"outcome": {"type": "windows_exit", "code": 101}}
        with patch.object(JOBS, "fixture_bundle", side_effect=lambda repo, bundle, commit: bundle.write_bytes(b"bundle")), patch.object(JOBS, "Channel", return_value=channel):
            with self.assertRaisesRegex(RuntimeError, "gate failed"):
                JOBS.run_preparation_case(self.root, self.runner, self.root, "failed", self.root, "commit", "tree", "sh run.sh")
        channel.close.assert_called_once()

    def test_crash_dump_probe_fits_its_own_job_command(self):
        command = JOBS.crash_dump_command()
        self.assertLess(len(JOBS.BUN_VERSION_CHECK + " || exit $?; " + command), 8000)
        probe = base64.b64decode(command.split()[-1]).decode("utf-16-le")
        self.assertEqual(probe, (HERE / "qualify-crash-dumps.ps1").read_text())
        for witness in ("core::arch::asm!", "in(reg) 0usize", "& rustc", "Start-Process",
                        "$process.ExitCode -ne -1073741819", "Expected 0xC0000005",
                        "UtcNow.AddSeconds(30)", "C:\\CrashDumps", "$name.exe.$($process.Id).dmp",
                        "[IO.File]::Open", "'Open', 'Read', 'ReadWrite'", "$stream.Length -gt 0",
                        "$stream.ReadByte() -ge 0", "$stream.Dispose()"):
            self.assertIn(witness, probe)
        run_source = (HERE / "qualify-jobs.py").read_text().split("def run(root, runner, evidence, gate, vm_processors, vm_memory_mib):", 1)[1]
        self.assertLess(run_source.index("qualify_crash_dumps(root, runner, evidence)"), run_source.index("for iteration in range(5)"))

    def test_crash_dump_probe_ships_with_full_hyperv_qualification(self):
        for filename in ("install.ps1", "update-functions.ps1", "test_scripts.ps1"):
            with self.subTest(filename=filename):
                source = (HERE / filename).read_text()
                payloads = re.findall(r"@\([^\n]*'qualify-jobs.py'[^\n]*\)", source)
                self.assertTrue(payloads)
                for payload in payloads:
                    self.assertIn("'qualify-crash-dumps.ps1'", payload)
        qualification = (HERE / "qualify.ps1").read_text()
        self.assertLess(
            qualification.index('& $Python "$Root\\bin\\qualify-jobs.py" --root $Root --evidence "$Evidence\\real-jobs"'),
            qualification.index("Open-RunnerQualificationGate $Root"))

    def test_crash_dump_qualification_requires_successful_job_and_dump_marker(self):
        for code, marker in ((0, True), (0, False), (1, True)):
            with self.subTest(code=code, marker=marker):
                channel = Mock()
                def until(kind, output=None):
                    if kind == "terminal":
                        assert output is not None
                        if marker:
                            output.extend(b"PASS job-crash-dump readable non-empty minidump: C:\\CrashDumps\\probe.dmp")
                        return dict(outcome=dict(type="windows_exit", code=code))
                channel.until.side_effect = until
                with patch.object(JOBS, "no_lockfile_fixture", return_value=("commit", "tree")), \
                        patch.object(JOBS, "fixture_bundle", side_effect=lambda repo, bundle, commit: bundle.write_bytes(b"bundle")), \
                        patch.object(JOBS, "Channel", return_value=channel):
                    if code == 0 and marker:
                        JOBS.qualify_crash_dumps(self.root, self.runner, self.root)
                    else:
                        with self.assertRaises(RuntimeError):
                            JOBS.qualify_crash_dumps(self.root, self.runner, self.root)
                request = channel.send.call_args_list[0].args[0]
                self.assertEqual(request["platform"], "windows")
                self.assertTrue(request["command"].endswith(JOBS.crash_dump_command()))
                channel.close.assert_called_once()

    def test_source_seal_qualification_requires_positive_acknowledgement(self):
        for protection in (None, False, True):
            with self.subTest(protection=protection):
                channel = Mock()
                channel.until.return_value = dict(outcome=dict(type="windows_exit", code=0), source_read_only=protection)
                with patch.object(JOBS, "no_lockfile_fixture", return_value=("commit", "tree")), \
                        patch.object(JOBS, "fixture_bundle", side_effect=lambda repo, bundle, commit: bundle.write_bytes(b"bundle")), \
                        patch.object(JOBS, "Channel", return_value=channel):
                    if protection is True:
                        JOBS.qualify_source_seal(self.root, self.runner, self.root)
                    else:
                        with self.assertRaisesRegex(RuntimeError, "positive protection acknowledgement"):
                            JOBS.qualify_source_seal(self.root, self.runner, self.root)
                command = channel.send.call_args_list[0].args[0]["command"]
                self.assertIn("if printf changed > run.sh", command)
                self.assertIn("printf allowed > source-seal-new", command)
                channel.close.assert_called_once()

    def test_preparation_only_cli_submits_only_the_two_preparation_cases(self):
        evidence = self.root / "preparation-evidence"
        with patch.object(JOBS, "qualify_preparation_cases") as cases, patch.object(JOBS, "run") as full:
            JOBS.main(["--root", str(self.root), "--evidence", str(evidence), "--preparation-only"])
        cases.assert_called_once_with(self.root, self.runner, evidence)
        full.assert_not_called()

    def test_fixture_bundle_refs_match_snapshot_transport_and_import_commits(self):
        def git(repo, *args):
            return subprocess.check_output(["git", "-C", str(repo), *args], stderr=subprocess.STDOUT).decode().strip()

        repo = self.root / "fixture"
        bundle = self.root / "fixture.bundle"
        with patch.object(JOBS, "git", side_effect=git):
            commit, tree = JOBS.fixture(repo)
            JOBS.fixture_bundle(repo, bundle, commit)
        heads = git(repo, "bundle", "list-heads", str(bundle)).splitlines()
        self.assertEqual(len(heads), 1, heads)
        oid, ref = heads[0].split(" ", 1)
        self.assertEqual(oid, commit)
        self.assertRegex(ref, r"^refs/ck-motor/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/snapshot$")
        self.assertEqual(git(repo, "for-each-ref", "--format=%(refname)", "refs/ck-motor/"), "")
        self.assertGreater(bundle.stat().st_size, 65536)
        git(repo, "bundle", "verify", str(bundle))
        mirror = self.root / "mirror.git"
        mirror.mkdir()
        git(mirror, "init", "--bare")
        git(mirror, "fetch", "--no-tags", "--no-write-fetch-head", str(bundle), ref)
        # Both request commit fields equal commit; verify it and its tree from
        # an empty mirror, not from the source repository that already had them.
        self.assertEqual(git(mirror, "cat-file", "-t", commit), "commit")
        self.assertEqual(git(mirror, "rev-parse", commit + "^{tree}"), tree)
        print("PASS fixture-bundle-list-heads " + heads[0], flush=True)

    def test_fixture_bundle_cleans_temporary_ref_after_creation_failure(self):
        def git(repo, *args):
            if args[:2] == ("bundle", "create"):
                raise RuntimeError("fixture bundle creation failed")
            return subprocess.check_output(["git", "-C", str(repo), *args], stderr=subprocess.STDOUT).decode().strip()

        repo = self.root / "fixture"
        with patch.object(JOBS, "git", side_effect=git):
            commit, _ = JOBS.fixture(repo)
            with self.assertRaisesRegex(RuntimeError, "fixture bundle creation failed"):
                JOBS.fixture_bundle(repo, self.root / "fixture.bundle", commit)
        self.assertEqual(git(repo, "for-each-ref", "--format=%(refname)", "refs/ck-motor/"), "")


if __name__ == "__main__":
    unittest.main()
