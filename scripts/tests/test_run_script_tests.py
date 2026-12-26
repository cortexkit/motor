"""Exercise the script test gate without running the repository's suite."""

import contextlib
import importlib.util
import io
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("run_script_tests", ROOT / "scripts/run-script-tests.py")
assert SPEC is not None and SPEC.loader is not None
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)


class ScriptTestCensusTests(unittest.TestCase):
    def setUp(self):
        scratch = Path(os.environ.get("TMPDIR", ROOT / "target/scratch"))
        scratch.mkdir(parents=True, exist_ok=True)
        temp = tempfile.TemporaryDirectory(prefix="script-test-census-", dir=scratch)
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def put(self, path, source):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(source)

    def run_gate(self, tests, operator_tests):
        stderr = io.StringIO()
        with mock.patch.multiple(gate, ROOT=self.root, TEST_FILES=tests,
                                 SEPARATE_TESTS={}, OPERATOR_TESTS=operator_tests), \
             contextlib.redirect_stderr(stderr):
            status = gate.main()
        return status, stderr.getvalue()

    def test_unlisted_file_is_refused_then_registered_test_runs(self):
        portable = "scripts/fixtures/test_portable.py"
        operator = "script/fixtures/test_root_only.py"
        self.put(portable, "import unittest\n"
                 "class Fixture(unittest.TestCase):\n"
                 "    def test_reaches_gate(self):\n"
                 "        from gate_fixture_support import failure\n"
                 "        self.fail(failure)\n")
        self.put("scripts/fixtures/gate_fixture_support.py", "failure = 'fixture ran'\n")
        self.put(operator, "raise AssertionError('operator module was imported')\n")
        exceptions = {operator: "requires a private mount namespace"}

        status, stderr = self.run_gate([], exceptions)
        self.assertEqual(status, 1)
        self.assertIn(f"unlisted script test: {portable}", stderr)

        status, stderr = self.run_gate([portable], exceptions)
        self.assertEqual(status, 1)
        self.assertIn("test_reaches_gate", stderr)
        self.assertIn("AssertionError: fixture ran", stderr)
        self.assertIn("Ran 1 test", stderr)

    def test_empty_test_module_fails_even_when_other_module_has_tests(self):
        portable, empty = "scripts/test_populated.py", "script/test_empty.py"
        self.put(portable, "import unittest\n"
                 "class Fixture(unittest.TestCase):\n"
                 "    def test_sample(self): pass\n")
        self.put(empty, "import unittest\n")
        status, stderr = self.run_gate([portable, empty], {})
        self.assertEqual(status, 1)
        self.assertIn(f"no script tests were loaded from {empty}", stderr)

    def test_census_refuses_stale_duplicate_and_unexplained_entries(self):
        present = "script/test_fixture.ps1"
        stale = "script/test_removed.sh"
        self.put(present, "")
        self.assertEqual(gate.census(self.root, [present], {}, {present: "", stale: "removed"}), [
            f"script test listed more than once: {present}",
            f"script test exception needs a reason: {present}",
            f"stale script test entry: {stale}",
        ])


if __name__ == "__main__":
    unittest.main()
