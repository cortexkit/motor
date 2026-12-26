#!/usr/bin/env python3
"""Run the unit tests of motor's Python scripts as one suite.

CI and the server gate both run this script. Register new Python unit tests by
path in TEST_FILES. Test files named test_* or test-* (or ending in _tests or
-tests) must be registered here or have a documented separate entry point.
"""
from __future__ import annotations

import contextlib
import importlib.util
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

TEST_FILES = [
    "script/test_remote_cache_measure.py",
    "script/boat-probe/test_probe.py",
    "script/boat-probe/test_cache_bench.py",
    "script/boat-probe/test_cache_live.py",
    "script/boat-probe/test_runner_prerequisites.py",
    "script/boat-probe/test_runner_host.py",
    "script/boat-probe/test_resources.py",
    "script/boat-probe/test_disk_quota.py",
    "script/boat-probe/test_pid_namespace.py",
    "script/boat-image/test_boat_image.py",
    "script/boat-image/test_git_seed.py",
    "script/cache-bench/test_bench.py",
    "script/cache-bench/test_schedule.py",
    "script/hosted-host/test_hosted_host.py",
    "script/hosted-host/test_switch_mode.py",
    "script/macos-runner/test_macos_runner.py",
    "script/macos-runner/test_qualification.py",
    "script/runner/network-check-tests.py",
    "script/runner/test_check_nested_js.py",
    "script/runner/test_check_nested_cargo.py",
    "script/runner/test_deploy.py",
    "script/runner/test_inbound_policy.py",
    "script/runner/test_install_npm_tool.py",
    "script/runner/test_install_units.py",
    "script/runner/test_journal_retention.py",
    "script/runner/test_review_reaper.py",
    "script/runner/test_sync_lock.py",
    "script/runner/test_toolchain_parity.py",
    "script/runner/test_cargo_seed.py",
    "script/runner/test_job_sandbox_probe.py",
    "script/tenant-provision/test_provision.py",
    "script/tenant-provision/test_capacity.py",
    "script/tenant-provision/test_resize.py",
    "script/tenant-image/test_tenant_image.py",
    "script/tenant-image/test_qualify.py",
    "script/tenant-image/test_job_images.py",
    "script/tenant-image/test_build_storage.py",
    "script/tenant-image/test_build_guest_test.py",
    "script/tenant-vm-spike/test_hosted_spike.py",
    "script/windows-vm/test_control.py",
    "script/windows-vm/test_provisioning.py",
    "script/windows-runner/test_cache_manifest.py",
    "script/windows-runner/test_cache_disk_inventory.py",
    "script/windows-runner/test_repin_manifest.py",
    "script/windows-runner/test_diagnose_connect.py",
    "script/windows-runner/test_install_script.py",
    "script/windows-runner/test_dot_sources.py",
    "script/windows-runner/test_admission_gate.py",
    "script/windows-runner/test_powershell_precedence.py",
    "script/windows-runner/test_parent_identity.py",
    "script/windows-runner/test_qualify_jobs.py",
    "script/windows-runner/test_qualify_peer.py",
    "script/windows-runner/test_trusted_prep_launch.py",
    "script/hyperv-spike/test_seed.py",
    "script/hyperv-spike/test_account_serial.py",
    "scripts/tests/test_python_version.py",
    "scripts/tests/test_gate.py",
    "scripts/tests/test_no_build_scripts.py",
    "scripts/tests/test_run_script_tests.py",
    "scripts/tests/test_build_ck_motor_card.py",
    "scripts/tests/test_release_assets.py",
    "scripts/tests/test_release_builds.py",
    "scripts/tests/test_safety_fences.py",
    "scripts/tests/test_source_file_size.py",
    "scripts/tests/test_test_binary_fold.py",
    "scripts/tests/test_unreachable_modules.py",
    "scripts/test_per_job_rates.py",
]

# These are run directly by the gates or through a crate's test suite.
SEPARATE_TESTS = {
    "scripts/test-binary-fold.py": "standalone binary-layout gate",
    "scripts/test-dev-binaries.py": "standalone development-binary gate",
    "scripts/test-scratch.py": "standalone scratch-path gate",
    "scripts/tests/test_build_budget.py": "launched by prefrontal-build-slot's lifecycle integration test",
}

OPERATOR_TESTS = {
    "script/tenant-image/test_mount_alias_root.py": "image qualification runs real mounts as root in a private namespace",
    "script/hyperv-spike/test_spike.ps1": "Hyper-V operator checks run with PowerShell",
    "script/hyperv-spike/test_servicing.ps1": "invoked by test_spike.ps1 for the servicing fixtures",
    "script/windows-runner/test_scripts.ps1": "Windows PowerShell suite uses temporary VHD fixtures",
    "script/windows-runner/test_hosted.ps1": "invoked by the Windows PowerShell suite for lifecycle/config fixtures",
    "script/windows-runner/test_hold.ps1": "requires elevation and Windows account identities",
    "script/windows-runner/test_slot_cleanup.ps1": "Windows PowerShell fixture uses local Windows job disk paths",
    "script/windows-vm/test_provisioning.ps1": "PowerShell baseline provisioning fixtures run separately from Python",
    "script/windows-vm/test_pipestatus.ps1": "runs the actual Git Bash installed on Windows",
    "script/windows-vm/test_link_targets.ps1": "PowerShell qualification fixture compares Windows link targets",
}


def census(root: Path, test_files, separate_tests, operator_tests) -> list[str]:
    candidates = {
        path.relative_to(root).as_posix()
        for directory in ("script", "scripts")
        for path in (root / directory).rglob("*")
        if path != root / "scripts/run-script-tests.py"
        and path.suffix in (".py", ".ps1", ".sh")
        and (path.stem.startswith(("test_", "test-")) or path.stem.endswith(("_tests", "-tests")))
        and path.is_file()
    }
    listed = set()
    errors = []
    for path in [*test_files, *separate_tests, *operator_tests]:
        if path in listed:
            errors.append(f"script test listed more than once: {path}")
        listed.add(path)
    for exceptions in (separate_tests, operator_tests):
        for path, reason in exceptions.items():
            if not reason.strip():
                errors.append(f"script test exception needs a reason: {path}")
    errors.extend(f"unlisted script test: {path}" for path in sorted(candidates - listed))
    errors.extend(f"stale script test entry: {path}" for path in sorted(listed - candidates))
    return errors


@contextlib.contextmanager
def script_directory(directory: Path):
    sys.path.insert(0, str(directory))
    try:
        yield
    finally:
        sys.path.remove(str(directory))


class ScriptSuite(unittest.TestSuite):
    def __init__(self, path: Path, tests: unittest.TestSuite):
        super().__init__(tests)
        self.directory = path.parent

    def run(self, result, debug=False):
        # A test can load a sibling script after the test module was imported.
        with script_directory(self.directory):
            return super().run(result, debug)


def load(relative: str) -> unittest.TestSuite:
    path = ROOT / relative
    name = "script_test_" + relative.removesuffix(".py").replace("/", "__").replace("-", "_")
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise ImportError(f"cannot load {relative}")
    module = importlib.util.module_from_spec(spec)
    with script_directory(path.parent):
        sys.modules[name] = module
        spec.loader.exec_module(module)
    return ScriptSuite(path, unittest.defaultTestLoader.loadTestsFromModule(module))


def main() -> int:
    errors = census(ROOT, TEST_FILES, SEPARATE_TESTS, OPERATOR_TESTS)
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    if not TEST_FILES:
        print("no script tests were registered", file=sys.stderr)
        return 1
    suite = unittest.TestSuite()
    for relative in TEST_FILES:
        tests = load(relative)
        if tests.countTestCases() == 0:
            print(f"no script tests were loaded from {relative}", file=sys.stderr)
            return 1
        suite.addTest(tests)
    result = unittest.TextTestRunner(verbosity=1).run(suite)
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
