"""Run with python3 -m unittest -v script/hosted-host/test_hosted_host.py."""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
spec = importlib.util.spec_from_file_location("hosted_host", HERE / "hosted_host.py")
if spec is None or spec.loader is None:
    raise ImportError("cannot load hosted_host.py")
hosted = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hosted)
cache_spec = importlib.util.spec_from_file_location('apt_cache', HERE / 'install-apt-cache.py')
if cache_spec is None or cache_spec.loader is None:
    raise ImportError('cannot load install-apt-cache.py')
apt_cache = importlib.util.module_from_spec(cache_spec)
cache_spec.loader.exec_module(apt_cache)


HOST_ID = "test-host"
GIB = 1024**3
PER_JOB = {"workspace_disk_cap_bytes": 20 * GIB, "vcpu_ceiling": 8, "permit_budget": 32}
JOB_VMS = {"uid_base": 500000, "uid_count": 100, "memory_max_bytes": 32 * GIB,
           "workspace_disk_max_bytes": 24 * GIB}
CAPACITY = {"host_reserve_bytes": 4 * GIB, "windows_vm_bytes": 0}


def renderer_cli(*args):
    """Run the renderer's parser without touching host services."""
    stdout, stderr = io.StringIO(), io.StringIO()
    with mock.patch.object(hosted.sys, "argv", ["hosted_host.py", *map(str, args)]), \
            contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
        try:
            code = hosted.main()
        except SystemExit as error:
            assert isinstance(error.code, int)
            code = error.code
    return subprocess.CompletedProcess(args, code, stdout.getvalue(), stderr.getvalue())

class HostedHostConfigTests(unittest.TestCase):
    def test_per_job_settings_are_explicit_and_copied_without_defaults(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "per-job.json"
            path.write_text(json.dumps(PER_JOB))
            result = renderer_cli("host", "--host-id", HOST_ID, "--per-job-settings", path)
            self.assertEqual(result.returncode, 0, result.stderr)
            config = json.loads(result.stdout)
            self.assertEqual(set(config), {"host_id", "listen", "certificate", "private_key", "host_signing_key",
                                          "journal_dir", "helper_socket", "resolvers", "admin_socket", "storage",
                                          "mode", "per_job"})
            self.assertEqual((config["mode"], config["per_job"]), ("per_job", PER_JOB))
            self.assertEqual(config["resolvers"], ["1.1.1.1", "9.9.9.9"])
            self.assertNotEqual(renderer_cli("host", "--host-id", HOST_ID).returncode, 0)
            self.assertNotEqual(renderer_cli("host", "--host-id", HOST_ID, "--per-job-settings", path,
                                             "--mode", "tenant").returncode, 0)

    def test_helper_render_keeps_explicit_job_limits_and_only_the_host_uid(self):
        with mock.patch.object(hosted, "memtotal_bytes", return_value=64 * GIB):
            helper = hosted.helper_config(HOST_ID, 998, 997, "enp6s0", "8.8.8.8", JOB_VMS, PER_JOB, CAPACITY)
        self.assertEqual(helper, {"host_id": HOST_ID, "uplink": "enp6s0", "public_ipv4": "8.8.8.8",
                                 "allowed_uids": [998], "socket_gid": 997, "job_vms": JOB_VMS,
                                 "firecracker": str(hosted.FIRECRACKER / "firecracker"),
                                 "jailer": str(hosted.FIRECRACKER / "jailer")})

    def test_helper_reuses_installed_limits_and_does_not_require_slot_fields(self):
        with tempfile.TemporaryDirectory() as directory:
            current, settings = (Path(directory) / name for name in ("current.json", "settings.json"))
            settings.write_text(json.dumps(PER_JOB))
            with mock.patch.object(hosted, "HELPER_CONFIG", current), mock.patch.object(hosted, "trusted"), \
                    mock.patch.object(hosted, "read_capacity", return_value=CAPACITY), \
                    mock.patch.object(hosted, "memtotal_bytes", return_value=64 * GIB):
                args = ("helper", "--host-id", HOST_ID, "--uid", 998, "--gid", 997, "--uplink", "eth0",
                        "--public-ip", "8.8.8.8", "--per-job-settings", settings)
                self.assertIn("--job-vm-settings is required", renderer_cli(*args).stderr)
                current.write_text(json.dumps({"job_vms": JOB_VMS, "slots": [], "jwks_url": "https://example.test"}))
                result = renderer_cli(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        helper = json.loads(result.stdout)
        self.assertNotIn("slots", helper)
        self.assertEqual(helper["job_vms"], JOB_VMS)
        self.assertEqual(helper["jwks_url"], "https://example.test")

    def test_helper_rejects_job_limits_above_host_memory_or_below_host_disk_cap(self):
        for limits, message in ((dict(JOB_VMS, memory_max_bytes=64 * GIB), "exceed MemTotal"),
                                (dict(JOB_VMS, workspace_disk_max_bytes=GIB), "below per_job.workspace_disk_cap_bytes"),
                                ({}, "job_vms.uid_base")):
            with self.subTest(limits=limits), mock.patch.object(hosted, "memtotal_bytes", return_value=64 * GIB), \
                    self.assertRaisesRegex(ValueError, message):
                hosted.helper_config(HOST_ID, 998, 997, "eth0", "8.8.8.8", limits, PER_JOB, CAPACITY)

    def test_installed_config_compares_active_values_without_rewriting(self):
        with tempfile.TemporaryDirectory() as directory:
            current, expected = (Path(directory) / name for name in ("installed", "rendered"))
            current.write_text('{"slots": [], "job_vms": {"uid_count": 10}}')
            expected.write_text('{"job_vms": {"uid_count": 10}}')
            hosted.verify_installed(current, expected)
            self.assertIn("slots", json.loads(current.read_text()))
            expected.write_text('{"job_vms": {"uid_count": 20}}')
            with self.assertRaisesRegex(ValueError, "differs from the configuration"):
                hosted.verify_installed(current, expected)

    def test_public_ipv4_is_discovered_never_private_or_ambiguous(self):
        output = ("2: eno1    inet 1.2.3.4/24 brd 1.2.3.255 scope global eno1\\       valid_lft forever\n"
                  "3: br0    inet 10.200.1.1/30 scope global br0\\       valid_lft forever\n")
        self.assertEqual(hosted.public_ipv4(output), "1.2.3.4")
        with self.assertRaises(ValueError):
            hosted.public_ipv4("3: br0    inet 10.200.1.1/30 scope global br0\n")
        with self.assertRaises(ValueError):
            hosted.public_ipv4(output + "4: eno2    inet 1.2.3.5/24 scope global eno2\n")

    def test_motor_host_unit_runs_unprivileged_after_the_helper_with_only_config_paths_writable(self):
        unit = (REPO / "crates/motor-host/systemd/motor-host.service").read_text()
        settings = {}
        for line in unit.splitlines():
            if "=" in line and not line.startswith("#"):
                key, value = line.split("=", 1)
                settings.setdefault(key, []).append(value)
        config = hosted.host_config(HOST_ID, hosted.PORT, PER_JOB)
        self.assertEqual(settings["ExecStart"], ["/usr/local/bin/motor-host /etc/motor-host/host.json"])
        self.assertEqual(settings["User"], ["motor-host"])
        self.assertEqual(settings["LimitCORE"], ["0"])
        self.assertIn("motor-vm-helper.service", settings["Requires"][0].split())
        self.assertIn("motor-vm-helper.service", settings["After"][0].split())
        self.assertEqual(settings["ReadWritePaths"], [config["journal_dir"]])
        self.assertEqual(settings["RuntimeDirectory"], [Path(config["admin_socket"]).parent.name])
        self.assertEqual(Path(config["admin_socket"]).parent.parent, Path("/run"))
        for key, value in (("NoNewPrivileges", "yes"), ("PrivateTmp", "yes"), ("ProtectSystem", "strict"),
                           ("CapabilityBoundingSet", "")):
            self.assertEqual(settings[key], [value], key)
        helper = (REPO / "crates/motor-vm-helper/systemd/motor-vm-helper.service").read_text()
        self.assertIn("ExecStart=/usr/local/libexec/motor-vm-helper --config /etc/motor-vm-helper.json", helper)

class AdminSocketTests(unittest.TestCase):
    def test_initial_image_publication_uses_helper_line_protocol_and_checks_reply(self):
        for reply, error in ((b'{"result":"ok"}\n', None),
                             (b'{"result":"error"}\n', "publication refused"),
                             (b'{"result":"ok"}', "truncated or oversized")):
            with self.subTest(reply=reply), tempfile.TemporaryDirectory() as directory:
                path = Path(os.path.relpath(Path(directory) / "helper.sock"))
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
                    listener.bind(str(path))
                    listener.listen(1)
                    requests = []

                    def respond():
                        peer, _ = listener.accept()
                        with peer, peer.makefile("rb") as stream:
                            requests.append(json.loads(stream.readline()))
                            peer.sendall(reply)

                    thread = threading.Thread(target=respond)
                    thread.start()
                    try:
                        if error is None:
                            hosted.publish_initial_job_images("gen-1", path)
                        else:
                            with self.assertRaisesRegex(ValueError, error):
                                hosted.publish_initial_job_images("gen-1", path)
                    finally:
                        thread.join(timeout=3)
                    self.assertFalse(thread.is_alive())
                    self.assertEqual(requests, [{"op": "publish_job_images", "generation": "gen-1"}])

    def test_admin_exchange_frames_one_request_and_reply(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(os.path.relpath(Path(directory) / "admin.sock"))
            server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            server.bind(str(path))
            server.listen(1)
            received = {}

            def answer():
                connection, _ = server.accept()
                with connection:
                    (length,) = struct.unpack(">I", connection.recv(4, socket.MSG_WAITALL))
                    received.update(json.loads(connection.recv(length, socket.MSG_WAITALL)))
                    body = json.dumps({"ok": True, "journal": {"entries": []}}).encode()
                    connection.sendall(struct.pack(">I", len(body)) + body)

            thread = threading.Thread(target=answer)
            thread.start()
            try:
                reply = hosted.admin_exchange({"tenant": "tenant-1", "op": "diagnostics", "since_unix_s": 1}, path)
            finally:
                thread.join(10)
                server.close()
        self.assertEqual(received, {"tenant": "tenant-1", "op": "diagnostics", "since_unix_s": 1})
        self.assertEqual(reply, {"ok": True, "journal": {"entries": []}})


class HostStorageTests(unittest.TestCase):
    def test_storage_cli_sends_host_requests_and_prints_replies(self):
        cases = [
            (["storage-reserve", "--owner", "image-build", "--gib", "64", "--ttl-s", "3600"],
             {"op": "storage_reserve", "owner": "image-build", "bytes": 64 * 1024**3, "ttl_s": 3600},
             {"ok": True, "free_bytes": 70 * 1024**3, "threshold_bytes": 6 * 1024**3,
              "reserved_bytes": 64 * 1024**3}, 0),
            (["storage-reserve", "--owner", "image-build", "--gib", "65", "--ttl-s", "3600"],
             {"op": "storage_reserve", "owner": "image-build", "bytes": 65 * 1024**3, "ttl_s": 3600},
             {"ok": False, "error": "storage_reserve_short", "short_bytes": 1024**3}, 1),
            (["storage-release", "--owner", "image-build"],
             {"op": "storage_release", "owner": "image-build"}, {"ok": True}, 0),
        ]
        for args, request, reply, status in cases:
            with self.subTest(args=args), \
                    mock.patch.object(hosted.sys, "argv", ["hosted_host.py", *args]), \
                    mock.patch.object(hosted, "admin_exchange", return_value=reply) as exchange, \
                    mock.patch.object(hosted.sys, "stdout") as output:
                self.assertEqual(hosted.main(), status)
                exchange.assert_called_once_with(request)
                self.assertEqual(json.loads(output.write.call_args.args[0]), reply)


class HostDrainTests(unittest.TestCase):
    def test_bounded_start_cancel_and_no_ops_are_host_level(self):
        cases = [
            (hosted.bounded_drain_host, "begin_bounded_drain", {"ok": True, "accept_until_ms": 123}),
            (hosted.bounded_drain_host, "begin_bounded_drain", {"ok": True, "draining": True, "no_op": "already_draining"}),
            (hosted.cancel_bounded_drain_host, "cancel_bounded_drain", {"ok": True, "accept_until_ms": None}),
            (hosted.cancel_bounded_drain_host, "cancel_bounded_drain", {"ok": True, "draining": True, "no_op": "fully_drained; use undrain-host"}),
        ]
        for command, op, reply in cases:
            with self.subTest(op=op, reply=reply), mock.patch.object(hosted, "admin_exchange", return_value=reply) as exchange:
                self.assertEqual(command(), reply)
                exchange.assert_called_once_with({"op": op}, hosted.ADMIN_SOCKET)
        for command in (hosted.bounded_drain_host, hosted.cancel_bounded_drain_host):
            with mock.patch.object(hosted, "admin_exchange", return_value={"ok": False}):
                with self.assertRaisesRegex(ValueError, "motor-host refused"):
                    command()

    def test_bounded_cli_start_cancel_and_status(self):
        for command, function in [("bounded-drain-host", "bounded_drain_host"),
                                  ("cancel-bounded-drain-host", "cancel_bounded_drain_host")]:
            with self.subTest(command=command), \
                    mock.patch.object(hosted.sys, "argv", ["hosted_host.py", command]), \
                    mock.patch.object(hosted, function, return_value={"ok": True, "no_op": "already_draining"}) as call, \
                    mock.patch.object(hosted.sys, "stdout") as output:
                self.assertEqual(hosted.main(), 0)
                call.assert_called_once_with()
                self.assertIn("already_draining", output.write.call_args.args[0])
        with mock.patch.object(hosted.sys, "argv", ["hosted_host.py", "host-status"]), \
                mock.patch.object(hosted, "admin_exchange", return_value={"ok": True, "accept_until_ms": 123}) as exchange, \
                mock.patch.object(hosted.sys, "stdout") as output:
            self.assertEqual(hosted.main(), 0)
            exchange.assert_called_once_with({"op": "host_status"})
            self.assertIn('"accept_until_ms": 123', output.write.call_args.args[0])

    def test_waits_for_an_echo_strictly_after_the_set_not_a_stale_or_equal_time(self):
        stale = {"ok": True, "draining": True, "broker_draining": True,
                 "broker_heartbeat_at_ms": 99}
        replies = [{"ok": True, "draining": True, "set_at_ms": 100}, stale,
                   dict(stale, broker_heartbeat_at_ms=100),
                   dict(stale, broker_draining=False, broker_heartbeat_at_ms=101),
                   dict(stale, broker_heartbeat_at_ms=102)]
        clock = [0.0]
        with mock.patch.object(hosted, "admin_exchange", side_effect=replies) as exchange, \
                mock.patch.object(hosted.time, "monotonic", side_effect=lambda: clock[0]), \
                mock.patch.object(hosted.time, "sleep", side_effect=lambda seconds: clock.__setitem__(0, clock[0] + seconds)):
            result = hosted.drain_host(10)
        self.assertEqual(result["broker_heartbeat_at_ms"], 102)
        self.assertEqual([call.args[0] for call in exchange.call_args_list],
                         [{"op": "drain_host"}] + [{"op": "host_status"}] * 4)
        self.assertEqual(clock[0], 3)

    def test_timeout_without_a_new_echo_never_clears_the_drain(self):
        clock = [0.0]
        status = {"ok": True, "draining": True, "broker_draining": False,
                  "broker_heartbeat_at_ms": None}
        def answer(request, *args, **kwargs):
            return {"ok": True, "draining": True, "set_at_ms": 100} if request["op"] == "drain_host" else status
        with mock.patch.object(hosted, "admin_exchange", side_effect=answer) as exchange, \
                mock.patch.object(hosted.time, "monotonic", side_effect=lambda: clock[0]), \
                mock.patch.object(hosted.time, "sleep", side_effect=lambda seconds: clock.__setitem__(0, clock[0] + seconds)):
            with self.assertRaisesRegex(ValueError, "timed out.*broker draining echo.*do not switch"):
                hosted.drain_host(2)
        self.assertEqual(clock[0], 2)
        self.assertNotIn({"op": "undrain_host"}, [call.args[0] for call in exchange.call_args_list])

    def test_clear_is_host_level_and_refusals_are_errors(self):
        with mock.patch.object(hosted, "admin_exchange", return_value={"ok": True, "draining": False}) as exchange:
            self.assertFalse(hosted.undrain_host()["draining"])
        exchange.assert_called_once_with({"op": "undrain_host"}, hosted.ADMIN_SOCKET)
        with mock.patch.object(hosted, "admin_exchange", return_value={"ok": False, "error": "admin_refused"}):
            with self.assertRaisesRegex(ValueError, "refused drain_host"):
                hosted.drain_host()
            with self.assertRaisesRegex(ValueError, "refused undrain_host"):
                hosted.undrain_host()

    def test_cli_reports_timeout_and_clear(self):
        with mock.patch.object(hosted.sys, "argv", ["hosted_host.py", "drain-host", "--timeout", "3"]), \
                mock.patch.object(hosted, "drain_host", side_effect=ValueError("timed out waiting for broker draining echo")) as drain, \
                mock.patch.object(hosted.sys, "stderr"):
            self.assertEqual(hosted.main(), 2)
        drain.assert_called_once_with(3)
        with mock.patch.object(hosted.sys, "argv", ["hosted_host.py", "undrain-host"]), \
                mock.patch.object(hosted, "undrain_host", return_value={"ok": True, "draining": False}) as clear, \
                mock.patch.object(hosted.sys, "stdout"):
            self.assertEqual(hosted.main(), 0)
        clear.assert_called_once_with()


class InstallScriptTests(unittest.TestCase):
    def setUp(self):
        self.script = (HERE / "install.sh").read_text()

    def test_install_script_parses(self):
        subprocess.run(["bash", "-n", str(HERE / "install.sh")], check=True)

    def test_install_script_paths_are_the_rendered_config_paths(self):
        values = dict(re.findall(r"^([A-Z_]+)=(\S+)$", self.script, re.M))
        values = {k: re.sub(r"\$(\w+)", lambda m: values[m[1]], v) for k, v in values.items()}
        host = hosted.host_config(HOST_ID, hosted.PORT, PER_JOB)
        self.assertEqual(values["HELPER_CONFIG"], str(hosted.HELPER_CONFIG))
        self.assertEqual(values["FIRECRACKER_DIR"], str(hosted.FIRECRACKER))
        self.assertEqual(values["SIGNING_KEY"], host["host_signing_key"])
        self.assertEqual(values["TLS_CERT"], host["certificate"])
        self.assertEqual(values["TLS_KEY"], host["private_key"])
        self.assertEqual(values["JOURNAL_DIR"], host["journal_dir"])
        self.assertEqual(values["STORAGE"], host["storage"])
        self.assertEqual(values["HELPER_SOCKET"], host["helper_socket"])
        self.assertEqual(Path(values["KEY_DIR"]), Path(host["certificate"]).parent)

    def function(self, name):
        body = re.search(r"\n" + name + r"\(\) \{\n(.*?)\n\}\n", self.script, re.S)
        if body is None:
            self.fail(name)
        return body[0]

    def test_binary_check_requires_only_host_and_helper(self):
        script = '''
check=1 target_dir=$1 HOST_BINARY=/installed/motor-host HELPER_BINARY=/installed/motor-vm-helper
fail() { printf 'FAIL: %s\\n' "$*" >&2; exit 23; }
place() { printf '%s\\n' "$3"; }
''' + self.function("binaries") + "\nbinaries\n"
        with tempfile.TemporaryDirectory() as directory:
            release = Path(directory) / "release"
            release.mkdir()
            binaries = {name: release / name for name in ("motor-host", "motor-vm-helper")}
            for path in binaries.values():
                path.touch(mode=0o755)
            command = ["bash", "-ec", script, "_", directory]
            result = subprocess.run(command, capture_output=True, text=True, check=True)
            self.assertEqual(result.stdout.splitlines(), ["/installed/motor-host", "/installed/motor-vm-helper"])
            for name, path in binaries.items():
                with self.subTest(missing=name):
                    path.unlink()
                    result = subprocess.run(command, capture_output=True, text=True)
                    self.assertEqual(result.returncode, 23)
                    self.assertIn(f"missing build output {path}", result.stderr)
                    self.assertFalse(result.stdout)
                    path.touch(mode=0o755)

    def test_per_job_validator_refusal_stops_before_installation(self):
        stage = self.function("stage_host_config")
        for mode in ("install", "check", "start"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                (root / "release").mkdir()
                validator = '''#!/usr/bin/env bash
[ "$1" = check-config ] && [ -f "$2" ] || exit 99
echo 'validator rejection' >&2
exit 23
'''
                for binary in (root / "release/motor-host", root / "installed-host"):
                    binary.write_text(validator)
                    binary.chmod(0o755)
                settings = {"vcpu_ceiling": 8, "permit_budget": 32}
                (root / "settings.json").write_text(json.dumps(settings))
                script = '''
scratch=$1 target_dir=$1 HOST_BINARY=$1/installed-host HOST_CONFIG=$1/settings.json here=$2 mode=$3
check=1; [ "$mode" != install ] || check=0
host_id=test-host port=8443 per_job_settings=$1/settings.json
render() { python3 "$here/hosted_host.py" "$@"; }
''' + stage + '''
stage_host_config
echo installed > "$scratch/installed"
'''
                result = subprocess.run(["bash", "-ec", script, "_", directory, str(HERE), mode],
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode, 23, result.stderr)
                self.assertIn("validator rejection", result.stderr)
                self.assertFalse((root / "installed").exists())
                config = json.loads((root / "host.json").read_text())
                self.assertEqual(config["per_job"], settings)
        tail = self.script[self.script.index('[ "$build" = 1 ] && build_binaries'):]
        self.assertLess(tail.index("\nstage_host_config\n"), tail.index("\naccount\n"))
        self.assertLess(tail.index("\nstage_host_config\n"), tail.index("\nbinaries\n"))
        self.assertLess(tail.index("\nstage_host_config\n"), tail.index("\nconfigs\n"))

    def test_preflight_failure_stops_before_account_or_file_installation(self):
        dispatch = self.script[self.script.index("\nstage_host_config\n"):]
        fail = next(line for line in self.script.splitlines() if line.startswith("fail()"))
        script = fail + '''
mode=install problems=0 skipped=0
stage_host_config() { :; }
preflight() { fail "storage is not a private mount"; }
# Stop the harness if dispatch reaches the first operation that can write.
trap 'if [ "$BASH_COMMAND" = account ]; then echo "account stage reached" >&2; exit 97; fi' DEBUG
''' + dispatch
        result = subprocess.run(["bash", "-ec", script], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("FAIL: storage is not a private mount", result.stderr)
        self.assertIn("1 preflight problem(s); not installed", result.stderr)

    def test_configs_are_staged_where_the_helper_trusts_every_folder(self):
        # The helper checks a staged config with the rule that hosted.trusted
        # repeats. These are the modes of the standard folders on Ubuntu; every
        # other path is the private folder that mktemp makes.
        modes = {"/": 0o755, "/run": 0o755, "/var": 0o755, "/dev": 0o755,
                 "/tmp": 0o1777, "/var/tmp": 0o1777, "/dev/shm": 0o1777, "/run/lock": 0o1777}

        def lstat(path):
            return mock.Mock(st_uid=0, st_mode=stat.S_IFDIR | modes.get(str(path), 0o700))

        # Without a template mktemp uses TMPDIR or /tmp.
        staged = re.findall(r"^scratch=\$\(mktemp -d (/\S+)\)$", self.script, re.M)
        self.assertEqual(len(staged), 1, "one private folder with an absolute path")
        self.assertIn('> "$scratch/helper.json"', self.script)
        with mock.patch.object(Path, "lstat", lstat), \
                mock.patch.object(Path, "is_symlink", lambda _path: False):
            hosted.trusted(Path(staged[0]) / "helper.json")
            with self.assertRaisesRegex(ValueError, "non-writable"):
                hosted.trusted(Path("/tmp/tmp.XXXXXXXXXX/helper.json"))

    def test_helper_validator_refusal_replaces_no_installed_file(self):
        dispatch = self.script[self.script.index("\nstage_host_config\n"):]
        fail = next(line for line in self.script.splitlines() if line.startswith("fail()"))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "release").mkdir()
            validator = root / "release/motor-vm-helper"
            validator.write_text('#!/usr/bin/env bash\n[ "$1" = check-config ] && [ -f "$2" ] || exit 99\n'
                                 "echo 'validator rejection' >&2\nexit 23\n")
            validator.chmod(0o755)
            script = fail + '''
mode=install check=0 problems=0 skipped=0 helper_staged=0 scratch=$1 target_dir=$1 HOST_USER=motor-host
host_id=test-host uplink=eth0 public_ip=8.8.8.8 per_job_settings=$1/settings.json job_vm_settings= jwks_url=
id() { echo 990; }
render() { echo '{}'; }
stage_host_config() { :; }
preflight() { :; }
account() { :; }
binaries() { echo "binaries reached" >&2; exit 97; }
''' + self.function("stage_helper_config") + dispatch
            result = subprocess.run(["bash", "-ec", script, "_", directory], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("validator rejection", result.stderr)
        self.assertIn("FAIL: rendered helper configuration", result.stderr)
        self.assertIn("no binary, config or unit was replaced", result.stderr)

    def test_per_job_install_arguments_refuse_missing_settings(self):
        base = ["bash", str(HERE / "install.sh"), "--checkout", str(REPO),
                "--host-id", HOST_ID, "--uplink", "eth0"]
        for options, message in [
            ([], "--per-job-settings"),
            (["--per-job-settings", "settings.json", "--mode", "tenant"], "--mode must be per_job"),
        ]:
            result = subprocess.run([*base, *options], capture_output=True, text=True)
            self.assertEqual(result.returncode, 2, result.stderr)
            self.assertIn(message, result.stderr)
        self.assertIn('"$(installed "$HOST_CONFIG" mode)" = per_job', self.script)
        self.assertIn('per_job_settings=$scratch/per-job.json', self.script)

    def test_units_are_enabled_and_started_only_by_start_and_stopped_only_by_stop(self):
        start, stop = self.function("start_units"), self.function("stop_units")
        outside = self.script.replace(start, "").replace(stop, "")
        # Installing may restart journald to apply the host retention policy,
        # but never changes motor services or opens or closes the agent's port.
        self.assertEqual(outside.count('systemctl restart systemd-journald'), 1)
        outside = outside.replace('systemctl restart systemd-journald', '')
        self.assertIsNone(re.search(r"systemctl[^\n]*\b(start|restart|stop|enable|disable|--now)\b", outside))
        self.assertIsNone(re.search(r"\bufw (allow|delete|--force)", outside))
        self.assertEqual(re.findall(r"systemctl (enable --now [\w.-]+)", start),
                         ["enable --now motor-vm-helper.service", "enable --now motor-host.service"])
        self.assertEqual(re.findall(r"systemctl (\w+ --now [\w.-]+)", stop),
                         ["disable --now motor-host.service", "disable --now motor-vm-helper.service"])
        self.assertRegex(self.script, r'if \[ "\$mode" = start \]; then\n  start_units')
        self.assertRegex(self.script, r'if \[ "\$mode" = stop \]; then\n  stop_units')
        # Starting comes only after every check passed.
        self.assertLess(self.script.index('echo "$problems problem(s), $skipped declined'), self.script.index("then\n  start_units"))

    def test_identity_arguments_are_required_and_not_defaulted(self):
        self.assertIn("port='' host_id='' public_ip='' uplink=''", self.script)
        self.assertIn('[ -n "$host_id" ] || { echo "installing needs --host-id"', self.script)
        self.assertIn('[ -n "$uplink" ] || { echo "installing needs --uplink (no default)"', self.script)
        self.assertIn('uplink=$(installed "$HELPER_CONFIG" uplink)', self.script)

    def test_build_uses_rustup_when_there_is_no_runner_environment(self):
        build = self.function("build_binaries")
        self.assertIn('[ -f /srv/build/runner.env ] && source /srv/build/runner.env', build)
        self.assertIn('if ! command -v cargo >/dev/null && [ -f "$HOME/.cargo/env" ]; then source "$HOME/.cargo/env"; fi', build)

    def test_firewall_exception_is_the_one_inbound_policy_recognises(self):
        start = self.function("start_units")
        self.assertIn("ufw allow in proto tcp from any to 0.0.0.0/0 port \"$port\" comment motor-host-agent", start)
        self.assertIn("inbound_policy.py\" --host-agent-port \"$port\"", start)
        self.assertIn("# motor-host-agent", self.function("stop_units"))


class AptCacheInstallTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        for name, value in (('BUILD', self.root / 'build'),
                            ('CACHE', self.root / 'build/apt-cacher-ng'),
                            ('UNIT', self.root / 'etc/systemd/system/apt-cacher-ng.service.d/motor-cache.conf'),
                            ('CONFIG', self.root / 'etc/apt-cacher-ng/zz-motor-snapshot.conf')):
            patch = mock.patch.object(apt_cache, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        self.installed = set()
        self.calls = []

    def run_command(self, args, **kwargs):
        self.calls.append((args, kwargs))
        if args[0] == 'dpkg-query':
            present = args[-1] in self.installed
            return subprocess.CompletedProcess(args, 0 if present else 1, 'installed' if present else '')
        if args[0] == 'apt-get' and 'install' in args:
            self.installed.update(apt_cache.PACKAGES)
        if args[:3] == ['systemctl', 'enable', '--now']:
            self.assertTrue(apt_cache.CONFIG.exists(), 'never start the unconfigured listener')
            self.assertTrue(apt_cache.UNIT.exists())
        return subprocess.CompletedProcess(args, 0)

    def test_installer_is_idempotent_and_preserves_cached_packages(self):
        apt_cache.install(self.run_command)
        config = apt_cache.CONFIG.read_bytes()
        modified = apt_cache.CONFIG.stat().st_mtime_ns
        unit = apt_cache.UNIT.read_bytes()
        unit_modified = apt_cache.UNIT.stat().st_mtime_ns
        apt_cache.CACHE.mkdir(parents=True)
        cached = apt_cache.CACHE / 'cached.deb'
        cached.write_bytes(b'keep cached package')
        first_calls = list(self.calls)
        self.calls.clear()
        apt_cache.install(self.run_command)
        self.assertEqual(apt_cache.CONFIG.read_bytes(), config)
        self.assertEqual(apt_cache.CONFIG.stat().st_mtime_ns, modified)
        self.assertEqual(apt_cache.UNIT.read_bytes(), unit)
        self.assertEqual(apt_cache.UNIT.stat().st_mtime_ns, unit_modified)
        self.assertEqual(cached.read_bytes(), b'keep cached package')
        self.assertFalse(any(args[0] == 'apt-get' or 'mask' in args for args, _ in self.calls))
        commands = [args for args, _ in first_calls]
        self.assertLess(commands.index(['systemctl', 'mask', '--now', 'apt-cacher-ng.service']),
                        next(i for i, args in enumerate(commands) if args[0] == 'apt-get'))
        for args, options in first_calls:
            if args[0] == 'apt-get':
                self.assertEqual(options['env']['NEEDRESTART_MODE'], 'l')
                self.assertIn('Acquire::Retries=3', args)
        self.assertIn(f'CacheDir: {apt_cache.CACHE}\n'.encode(), config)
        self.assertIn(['install', '-d', '-o', 'apt-cacher-ng', '-g', 'apt-cacher-ng', '-m', '0750', str(apt_cache.CACHE)], commands)
        self.assertLess(commands.index(['systemctl', 'daemon-reload']),
                        commands.index(['systemctl', 'enable', '--now', 'apt-cacher-ng.service']))
        self.assertIn(f'RequiresMountsFor={apt_cache.CACHE}\n'.encode(), unit)
        self.assertIn(f'ConditionPathIsMountPoint={apt_cache.BUILD}\n'.encode(), unit)
        self.assertIn(f'ReadWritePaths={apt_cache.CACHE}\n'.encode(), unit)

    def test_proxy_is_loopback_only_and_caches_https_instead_of_tunnelling(self):
        config = apt_cache.configuration()
        self.assertIn('BindAddress: 127.0.0.1\n', config)
        self.assertIn('Port: 3142\n', config)
        self.assertIn('Remap-debian-snapshot: /debian-snapshot ; https://snapshot.debian.org/archive/debian\n', config)
        self.assertIn('NoSSLChecks: 0\n', config)
        self.assertNotIn('PassThroughPattern:', config)

    def test_snapshot_indexes_are_solid_and_all_cached_snapshot_files_are_retained(self):
        settings = dict(line.split(': ', 1) for line in apt_cache.configuration().splitlines()
                        if ': ' in line and not line.startswith('#'))
        solid = settings['SPfilePatternEx']
        retained = settings['WfilePatternEx']
        for path in ('/20261016T000000Z/dists/trixie/InRelease',
                     '/debian-snapshot/20261016T000000Z/dists/trixie/Release',
                     'debian-snapshot/20261016T000000Z/dists/trixie/main/binary-amd64/Packages.xz',
                     '/archive/debian/20261016T000000Z/dists/trixie/Release.gpg'):
            with self.subTest(path=path):
                self.assertIsNotNone(re.search(solid, path))
        self.assertIsNone(re.search(solid, '/debian-snapshot/dists/trixie/InRelease'))
        self.assertIsNone(re.search(solid, '/debian-snapshot/20261016T000000Z/pool/main/x/pkg.deb'))
        for path in ('debian-snapshot/20261016T000000Z/dists/trixie/InRelease',
                     'debian-snapshot/20261016T000000Z/pool/main/x/pkg.deb'):
            self.assertIsNotNone(re.search(retained, path))
        self.assertIsNone(re.search(retained, 'other-repository/pool/main/x/pkg.deb'))

    def test_missing_build_volume_refuses_before_installation(self):
        run = mock.Mock(side_effect=subprocess.CalledProcessError(1, ['mountpoint']))
        with self.assertRaises(subprocess.CalledProcessError):
            apt_cache.install(run)
        run.assert_called_once_with(['mountpoint', '-q', str(apt_cache.BUILD)], check=True)
        self.assertFalse(apt_cache.CONFIG.exists())

    def test_help_documents_the_mirror_without_installing(self):
        result = subprocess.run([sys.executable, str(HERE / 'install-apt-cache.py'), '--help'],
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('MOTOR_DEBIAN_MIRROR=http://127.0.0.1:3142/debian-snapshot/<snapshot>/', result.stdout)


if __name__ == "__main__":
    unittest.main()
