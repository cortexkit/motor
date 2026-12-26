#!/usr/bin/env python3
"""Render and check a hosted Linux server's configuration and issue admin commands."""
from __future__ import annotations

import argparse
import fcntl
import importlib.util
import ipaddress
import json
import math
import os
from pathlib import Path
import re
import socket
import stat
import struct
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parent

PORT = 8443
GIB = 1024**3
RESOLVERS = ["1.1.1.1", "9.9.9.9"]
FIRECRACKER = Path("/usr/local/lib/firecracker/1.17.0")
KEY_DIR = Path("/etc/motor-host/keys")
SIGNING_KEY = KEY_DIR / "host-signing.key"
TLS_CERT = KEY_DIR / "tls.crt"
TLS_KEY = KEY_DIR / "tls.key"
JOURNAL_DIR = Path("/var/lib/motor-host")
ADMIN_SOCKET = Path("/run/motor-host/admin.sock")
HELPER_SOCKET = Path("/run/motor-vm-helper.sock")
REGISTRY = Path("/etc/motor-vm-helper/tenants")
STORAGE = Path("/var/lib/motor-vm")
HELPER_CONFIG = Path("/etc/motor-vm-helper.json")

CAPACITY = Path("/etc/motor-host/capacity.json")
MEMINFO = Path("/proc/meminfo")
JOBS_DROP_IN = Path("/etc/systemd/system/motor-jobs.slice.d/50-capacity.conf")
U64_MAX = 2**64 - 1
# Old registry records without a page-cache allowance used 8 GiB.
DEFAULT_PAGE_CACHE_MIB = 8192
CAPACITY_KEYS = {"windows_vm_bytes", "host_reserve_bytes", "jobs_min_bytes", "storage_margin_bytes",
                 "growth_allowance_bytes", "tenant_memory_reserve_bytes"}




def host_config(host_id: str, port: int, per_job: dict) -> dict:
    """Render the configuration for a Linux host running one VM per job."""
    if not re.fullmatch(r"[A-Za-z0-9._-]{1,64}", host_id):
        raise ValueError("host_id must match [A-Za-z0-9._-]{1,64}")
    if not 1024 < port <= 65535:
        raise ValueError("host agent port must be 1025-65535: the agent has no bind capability")
    return {
        "host_id": host_id,
        # IPv4 only: the broker endpoint and the firewall exception are IPv4.
        "listen": f"0.0.0.0:{port}",
        "certificate": str(TLS_CERT),
        "private_key": str(TLS_KEY),
        "host_signing_key": str(SIGNING_KEY),
        "journal_dir": str(JOURNAL_DIR),
        "helper_socket": str(HELPER_SOCKET),
        "resolvers": RESOLVERS,
        "admin_socket": str(ADMIN_SOCKET),
        # The bind mount whose every ancestor is root-owned, which the helper also
        # uses; /srv/build/vm, its source, sits under an unprivileged-owned parent.
        "storage": str(STORAGE),
        "mode": "per_job",
        "per_job": per_job,
    }


def render_json(value) -> str:
    return json.dumps(value, indent=2) + "\n"


def read_object(path: Path) -> dict:
    value = json.loads(path.read_text())
    if not isinstance(value, dict):
        raise ValueError(f"{path} must contain a JSON object")
    return value


def helper_config(host_id, uid, gid, uplink, public_ip, job_vms, per_job, capacity, jwks_url=None):
    if uid <= 0 or gid <= 0:
        raise ValueError("the host agent account must not be root")
    if not isinstance(job_vms, dict):
        raise ValueError("job_vms must be a JSON object")
    for key in ("uid_base", "uid_count", "memory_max_bytes", "workspace_disk_max_bytes"):
        if not u64(job_vms.get(key), f"job_vms.{key}"):
            raise ValueError(f"job_vms.{key} must be positive")
    if job_vms["workspace_disk_max_bytes"] < u64(per_job.get("workspace_disk_cap_bytes"),
                                               "per_job.workspace_disk_cap_bytes"):
        raise ValueError("job_vms.workspace_disk_max_bytes is below per_job.workspace_disk_cap_bytes")
    memory = job_vms["memory_max_bytes"] + capacity["host_reserve_bytes"] + capacity["windows_vm_bytes"]
    if memory > memtotal_bytes():
        raise ValueError("job_vms.memory_max_bytes and host/Windows memory reserves exceed MemTotal")
    network = load_network_policy().checked_settings({"uplink": uplink, "public_ipv4": public_ip})
    config = {
        **network, "host_id": host_id, "allowed_uids": [uid], "socket_gid": gid,
        "jailer": str(FIRECRACKER / "jailer"), "firecracker": str(FIRECRACKER / "firecracker"),
        "job_vms": job_vms,
    }
    if jwks_url is not None:
        config["jwks_url"] = jwks_url
    return config


def render_helper(args):
    current = {}
    if HELPER_CONFIG.exists() or HELPER_CONFIG.is_symlink():
        trusted(HELPER_CONFIG)
        current = read_object(HELPER_CONFIG)
    if args.job_vm_settings is not None:
        job_vms = read_object(args.job_vm_settings)
    else:
        job_vms = current.get("job_vms")
        if job_vms is None:
            raise ValueError("--job-vm-settings is required when the installed helper has no job_vms settings")
    jwks_url = args.jwks_url if args.jwks_url is not None else current.get("jwks_url")
    return helper_config(args.host_id, args.uid, args.gid, args.uplink, args.public_ip,
                         job_vms, read_object(args.per_job_settings), read_capacity(), jwks_url)


def verify_installed(installed, expected):
    current = read_object(installed)
    reference = read_object(expected)
    if {key: current.get(key) for key in reference} != reference:
        raise ValueError(f"{installed} differs from the configuration rendered for this host")


def run(*args):
    return subprocess.run([str(a) for a in args], check=True, capture_output=True, text=True, timeout=300)


def u64(value, name):
    if type(value) is not int or not 0 <= value <= U64_MAX:
        raise ValueError(f"{name} must be a nonnegative u64 integer")
    return value


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate capacity.json key: {key}")
        result[key] = value
    return result


def read_capacity():
    try:
        fd = os.open(CAPACITY, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd) as source:
            metadata = os.fstat(source.fileno())
            if not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != 0 or metadata.st_mode & 0o022:
                raise ValueError("capacity.json must be a root-owned regular file, not group/world-writable")
            capacity = json.load(source, object_pairs_hook=unique_object)
    except (OSError, ValueError) as error:
        raise ValueError(f"invalid capacity.json: {error}") from error
    if type(capacity) is not dict or set(capacity) != CAPACITY_KEYS:
        raise ValueError("capacity.json must contain exactly the six capacity keys")
    for key, value in capacity.items():
        u64(value, f"capacity.json {key}")
    jobs_slice_limits(capacity)
    return capacity


def memtotal_bytes():
    try:
        text = MEMINFO.read_text()
    except (OSError, ValueError) as error:
        raise ValueError(f"cannot read MemTotal: {error}") from error
    matches = re.findall(r"^MemTotal:\s+([0-9]+) kB\s*$", text, re.MULTILINE)
    if len(matches) != 1:
        raise ValueError("missing or malformed MemTotal in /proc/meminfo")
    return u64(int(matches[0]) * 1024, "MemTotal conversion")


def minimum_memory_headroom_mib(guest_ram_mib):
    # Firecracker's bookkeeping grows with guest RAM and cannot be reclaimed
    # like the host page cache used for disk I/O.
    return max(2048, (guest_ram_mib * 3 + 99) // 100)


def check_memory_headroom(guest_ram_mib, headroom_mib):
    minimum = minimum_memory_headroom_mib(guest_ram_mib)
    if headroom_mib < minimum:
        raise ValueError(f"memory_headroom_mib {headroom_mib} MiB is below minimum {minimum} MiB "
                         f"for guest_ram_mib {guest_ram_mib} MiB in the installed VM registry")


def memory_fit(capacity):
    total = sum(capacity[key] for key in ("windows_vm_bytes", "host_reserve_bytes", "jobs_min_bytes"))
    for entry in sorted(REGISTRY.glob("*.json")):
        tenant = json.loads(entry.read_text())
        ram = u64(tenant["guest_ram_mib"], "guest_ram_mib")
        headroom = u64(tenant["memory_headroom_mib"], "memory_headroom_mib")
        page_cache = u64(tenant.get("page_cache_mib", DEFAULT_PAGE_CACHE_MIB), "page_cache_mib")
        check_memory_headroom(ram, headroom)
        total = u64(total + (ram + headroom + page_cache) * 1048576, "memory fit sum")
    u64(total, "memory fit sum")
    available = memtotal_bytes()
    if total > available:
        raise ValueError(f"memory fit requires {total} bytes, MemTotal is {available} bytes")


def jobs_slice_limits(capacity):
    jobs = u64(capacity["jobs_min_bytes"], "capacity.json jobs_min_bytes")
    windows = u64(capacity["windows_vm_bytes"], "capacity.json windows_vm_bytes")
    if jobs == 0:
        raise ValueError("capacity.json jobs_min_bytes must be at least 1")
    # Keep the configured Linux budget available when Windows memory is reserved.
    maximum = u64(jobs + windows, "capacity.json jobs-slice MemoryMax")
    high = maximum - maximum // 6
    return maximum, high


def jobs_slice_render(capacity):
    maximum, high = jobs_slice_limits(capacity)
    return f"[Slice]\nMemoryMax={maximum}\nMemoryHigh={high}\n"


def slice_properties(names):
    try:
        result = run("systemctl", "show", "-p", ",".join(names), "motor-jobs.slice")
    except (OSError, subprocess.SubprocessError) as error:
        raise ValueError(f"could not read motor-jobs.slice {','.join(names)}: {error}") from error
    values = dict(line.split("=", 1) for line in result.stdout.splitlines() if "=" in line)
    if any(name not in values for name in names):
        raise ValueError(f"missing motor-jobs.slice properties: {','.join(names)}")
    return values


def slice_bytes(value, name):
    if not re.fullmatch(r"[0-9]+", value):
        raise ValueError(f"motor-jobs.slice {name} is not a byte value: {value}")
    return u64(int(value), f"motor-jobs.slice {name}")


def verify_jobs_slice(capacity):
    try:
        exact = JOBS_DROP_IN.read_text() == jobs_slice_render(capacity)
    except OSError as error:
        raise ValueError(f"missing or unreadable jobs-slice drop-in: {JOBS_DROP_IN}") from error
    if not exact:
        raise ValueError("jobs-slice drop-in differs from capacity.json; run hosted_host.py apply-jobs-slice")
    values = slice_properties(("LoadState", "MemoryMax"))
    if values["LoadState"] == "not-found":
        return
    if values["LoadState"] != "loaded":
        raise ValueError(f"motor-jobs.slice LoadState={values['LoadState']}")
    maximum = slice_bytes(values["MemoryMax"], "MemoryMax")
    limit, _high = jobs_slice_limits(capacity)
    if maximum > limit:
        raise ValueError(f"motor-jobs.slice MemoryMax={maximum} exceeds {limit}")


def refuse_resize_journal():
    journals = sorted((STORAGE / "tenants").glob("*/resize.json"))
    if journals:
        raise ValueError(f"pending resize journal: {journals[0]}")


def apply_jobs_slice():
    # Validate before creating even the lock file, then re-read under the lock.
    read_capacity()
    with (STORAGE / "provision.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        capacity = read_capacity()
        refuse_resize_journal()
        memory_fit(capacity)
        rendered = jobs_slice_render(capacity)
        values = slice_properties(("LoadState", "MemoryCurrent", "ActiveState", "ControlGroup"))
        if values["LoadState"] == "not-found":
            current = 0
        elif values["LoadState"] == "loaded":
            # systemd synthesizes an unloaded slice as loaded but inactive,
            # without a cgroup or a memory counter. Only that empty state is zero.
            if (values["MemoryCurrent"] == "[not set]" and values["ActiveState"] == "inactive"
                    and values["ControlGroup"] == ""):
                current = 0
            else:
                current = slice_bytes(values["MemoryCurrent"], "MemoryCurrent")
        else:
            raise ValueError(f"motor-jobs.slice LoadState={values['LoadState']}")
        _maximum, high = jobs_slice_limits(capacity)
        if current > high:
            raise ValueError(f"motor-jobs.slice MemoryCurrent={current} exceeds rendered MemoryHigh={high}")
        JOBS_DROP_IN.parent.mkdir(parents=True, exist_ok=True)
        atomic(JOBS_DROP_IN, rendered)
        JOBS_DROP_IN.chmod(0o644)
        try:
            run("systemctl", "daemon-reload")
        except (OSError, subprocess.SubprocessError) as error:
            raise ValueError(f"failed to apply jobs-slice drop-in: {error}") from error
        verify_jobs_slice(capacity)


def sync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def atomic(path, value):
    tmp = path.with_name(path.name + ".pending")
    fd = os.open(tmp, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, 0o600)
    try:
        with os.fdopen(fd, "w") as out:
            out.write(value)
            out.flush()
            os.fsync(out.fileno())
        os.replace(tmp, path)
        sync_dir(path.parent)
    finally:
        tmp.unlink(missing_ok=True)


def trusted(path):
    for p in [path, *path.parents]:
        st = p.lstat()
        if p.is_symlink() or st.st_uid != 0 or st.st_mode & 0o022:
            raise ValueError(f"path must be root-owned, non-writable and not a symlink: {p}")


def load_network_policy():
    spec = importlib.util.spec_from_file_location('hosted_network_policy', HERE.parent / 'runner' / 'motor_network_policy.py')
    if spec is None or spec.loader is None:
        raise ImportError('cannot load host network policy')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def public_ipv4(ip_output: str) -> str:
    """The single global IPv4 address in `ip -4 -o addr show scope global`."""
    found = []
    for line in ip_output.splitlines():
        match = re.search(r"\binet (\d+\.\d+\.\d+\.\d+)/\d+", line)
        if match and ipaddress.IPv4Address(match[1]).is_global:
            found.append(match[1])
    if len(set(found)) != 1:
        raise ValueError(f"expected exactly one public IPv4 address, found {sorted(set(found))}; pass --public-ip")
    return found[0]




def admin_exchange(request: dict, path: Path = ADMIN_SOCKET, *, timeout: float = 60) -> dict:
    """One length-prefixed JSON request and reply on motor-host's admin socket."""
    body = json.dumps(request).encode()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(timeout)
        connection.connect(str(path))
        connection.sendall(struct.pack(">I", len(body)) + body)
        header = connection.recv(4, socket.MSG_WAITALL)
        if len(header) != 4:
            raise ValueError("motor-host closed the admin socket without a reply")
        (length,) = struct.unpack(">I", header)
        reply = b""
        while len(reply) < length:
            chunk = connection.recv(length - len(reply))
            if not chunk:
                raise ValueError("motor-host closed the admin socket mid-reply")
            reply += chunk
    return json.loads(reply)


def publish_initial_job_images(generation: str, path: Path = HELPER_SOCKET) -> None:
    """Publish the first generation before motor-host can open its admin socket."""
    request = json.dumps({"op": "publish_job_images", "generation": generation}).encode() + b"\n"
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(3600)
        connection.connect(str(path))
        connection.sendall(request)
        with connection.makefile("rb") as stream:
            reply = stream.readline(4097)
    if len(reply) > 4096 or not reply.endswith(b"\n"):
        raise ValueError("helper reply is truncated or oversized")
    result = json.loads(reply)
    if not isinstance(result, dict) or result.get("result") != "ok":
        raise ValueError(f"helper image publication refused: {result}")


def drain_host(timeout_s: float = 120, path: Path = ADMIN_SOCKET) -> dict:
    """Persist the drain and wait for a newer broker acknowledgement, not a stale echo."""
    if not math.isfinite(timeout_s) or timeout_s <= 0:
        raise ValueError("drain timeout must be a positive finite number of seconds")
    deadline = time.monotonic() + timeout_s
    try:
        reply = admin_exchange({"op": "drain_host"}, path, timeout=timeout_s)
        if reply.get("ok") is not True or reply.get("draining") is not True:
            raise ValueError(f"motor-host refused drain_host: {reply}")
        set_at_ms = reply.get("set_at_ms")
        if type(set_at_ms) is not int:
            raise ValueError("drain_host reply has no set_at_ms")
        while time.monotonic() < deadline:
            status = admin_exchange({"op": "host_status"}, path,
                                    timeout=max(0.001, deadline - time.monotonic()))
            if status.get("ok") is not True:
                raise ValueError(f"motor-host refused host_status: {status}")
            echoed_at_ms = status.get("broker_heartbeat_at_ms")
            if (status.get("draining") is True and status.get("broker_draining") is True
                    and type(echoed_at_ms) is int and echoed_at_ms > set_at_ms):
                return status
            time.sleep(min(1, max(0, deadline - time.monotonic())))
    except TimeoutError:
        pass
    raise ValueError(f"timed out after {timeout_s:g}s waiting for a new broker draining echo; "
                     "do not switch binaries; the host drain has not been cleared")


def bounded_drain_host(path: Path = ADMIN_SOCKET) -> dict:
    """Fix the host's acceptance deadline; host-status reports when it is fully drained."""
    reply = admin_exchange({"op": "begin_bounded_drain"}, path)
    if reply.get("ok") is not True:
        raise ValueError(f"motor-host refused begin_bounded_drain: {reply}")
    return reply


def cancel_bounded_drain_host(path: Path = ADMIN_SOCKET) -> dict:
    """Cancel only an active bound, never an operator's full drain."""
    reply = admin_exchange({"op": "cancel_bounded_drain"}, path)
    if reply.get("ok") is not True:
        raise ValueError(f"motor-host refused cancel_bounded_drain: {reply}")
    return reply


def undrain_host(path: Path = ADMIN_SOCKET) -> dict:
    """Resume fleet placement on the next accepted heartbeat."""
    reply = admin_exchange({"op": "undrain_host"}, path)
    if reply.get("ok") is not True or reply.get("draining") is not False:
        raise ValueError(f"motor-host refused undrain_host: {reply}")
    return reply




def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    network_install = commands.add_parser('install-network-settings')
    network_install.add_argument('--source', required=True, type=Path)
    host = commands.add_parser("host")
    host.add_argument("--host-id", required=True)
    host.add_argument("--port", type=int, default=PORT)
    host.add_argument("--mode", choices=("per_job",))
    host.add_argument("--per-job-settings", required=True, type=Path)
    helper = commands.add_parser("helper")
    helper.add_argument("--uid", type=int, required=True)
    helper.add_argument("--gid", type=int, required=True)
    helper.add_argument("--uplink", required=True)
    helper.add_argument("--public-ip", required=True)
    helper.add_argument("--host-id", required=True)
    helper.add_argument("--job-vm-settings", type=Path)
    helper.add_argument("--per-job-settings", required=True, type=Path)
    helper.add_argument("--jwks-url")
    commands.add_parser("apply-jobs-slice", help="apply the jobs slice limits from capacity.json")
    commands.add_parser("check-capacity", help="check installed capacity and jobs slice limits")
    verify = commands.add_parser("verify-installed", help="compare rendered fields with installed configuration")
    verify.add_argument("installed", type=Path)
    verify.add_argument("expected", type=Path)
    for name in ('network', 'check-uplink'):
        network = commands.add_parser(name)
        network.add_argument('--uplink', required=True)
        network.add_argument('--public-ip', required=True)
    commands.add_parser("public-ip")
    publish = commands.add_parser("publish-initial-job-images", help="publish with the helper as the motor-host account")
    publish.add_argument("generation")
    drain = commands.add_parser("drain-host", help="persist host drain and wait for the broker echo")
    drain.add_argument("--timeout", type=float, default=120, help="seconds to wait (default: 120)")
    commands.add_parser("undrain-host", help="clear the durable host drain")
    commands.add_parser("bounded-drain-host", help="empty the host while accepting jobs that fit its fixed deadline")
    commands.add_parser("cancel-bounded-drain-host", help="cancel an active bound; full drain requires undrain-host")
    commands.add_parser("host-status", help="show host drain, latest broker echo and live storage reservations")
    reserve = commands.add_parser("storage-reserve", help="reserve GiB on a serving per-job host")
    reserve.add_argument("--owner", required=True)
    reserve.add_argument("--gib", type=int, required=True)
    reserve.add_argument("--ttl-s", type=int, required=True)
    release = commands.add_parser("storage-release", help="release an owner's storage reservation")
    release.add_argument("--owner", required=True)
    args = parser.parse_args()
    try:
        if args.command in {"storage-reserve", "storage-release"}:
            request = {"op": args.command.replace("-", "_"), "owner": args.owner}
            if args.command == "storage-reserve":
                request.update(bytes=args.gib * GIB, ttl_s=args.ttl_s)
            reply = admin_exchange(request)
            sys.stdout.write(render_json(reply))
            return 0 if reply.get("ok") is True else 1
        if args.command in {"drain-host", "undrain-host", "host-status", "bounded-drain-host", "cancel-bounded-drain-host"}:
            if args.command == "drain-host":
                reply = drain_host(args.timeout)
            elif args.command == "undrain-host":
                reply = undrain_host()
            elif args.command == "bounded-drain-host":
                reply = bounded_drain_host()
            elif args.command == "cancel-bounded-drain-host":
                reply = cancel_bounded_drain_host()
            else:
                reply = admin_exchange({"op": "host_status"})
                if reply.get("ok") is not True:
                    raise ValueError(f"motor-host refused host_status: {reply}")
            sys.stdout.write(render_json(reply))
            return 0
        if args.command == 'install-network-settings':
            load_network_policy().install_settings(args.source)
            return 0
        if args.command in {'network', 'check-uplink'}:
            policy = load_network_policy()
            settings = policy.checked_settings({'uplink': args.uplink, 'public_ipv4': args.public_ip})
            if args.command == 'check-uplink':
                policy.validate_uplink(settings)
                print(f"uplink {args.uplink} is UP with public IPv4 {args.public_ip}")
            else:
                sys.stdout.write(render_json(settings))
            return 0
        if args.command == "public-ip":
            output = subprocess.run(["ip", "-4", "-o", "addr", "show", "scope", "global"],
                                    check=True, capture_output=True, text=True).stdout
            print(public_ipv4(output))
            return 0
        if args.command == "publish-initial-job-images":
            publish_initial_job_images(args.generation)
            return 0
        if args.command == "apply-jobs-slice":
            if os.geteuid() != 0:
                parser.error("apply-jobs-slice requires root on the VM host")
            trusted(STORAGE)
            apply_jobs_slice()
            return 0
        if args.command == "check-capacity":
            capacity = read_capacity()
            refuse_resize_journal()
            memory_fit(capacity)
            verify_jobs_slice(capacity)
            return 0
        if args.command == "verify-installed":
            trusted(args.installed)
            verify_installed(args.installed, args.expected)
            return 0
        if args.command == "host":
            value = host_config(args.host_id, args.port, read_object(args.per_job_settings))
        elif args.command == "helper":
            value = render_helper(args)
        else:
            parser.error(f"unknown command: {args.command}")
    except (ValueError, OSError) as error:
        print(f"hosted-host: {error}", file=sys.stderr)
        return 2
    sys.stdout.write(render_json(value))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
