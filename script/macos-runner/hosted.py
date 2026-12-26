"""Install the broker-facing daemon beside the macOS VM runner."""

import grp
import ipaddress
import json
import os
from pathlib import Path
import plistlib
import pwd
import re
import shutil
import stat
import subprocess

ACCOUNT = "motorhost"
GROUP = "motorchannels"
LABEL = "io.cortexkit.motor.host"
PLIST = Path("/Library/LaunchDaemons") / (LABEL + ".plist")
PLATFORM = "macos-arm64"


def channels(root):
    return root / "channels"


def host_config(root, accounts, endpoint, host_id, report_reservation=False):
    if not accounts or any(not re.fullmatch(r"(?:acct|org):[0-7][0-9A-HJKMNP-TV-Z]{25}", a) for a in accounts):
        raise ValueError("supply at least one --account (acct: or org: followed by a ULID)")
    match = re.fullmatch(r"([0-9.]+):([1-9][0-9]{0,4})", endpoint or "")
    if not match or int(match[2]) > 65535:
        raise ValueError("--endpoint must be a LAN IPv4 address and port")
    try:
        address = ipaddress.IPv4Address(match[1])
    except ValueError as error:
        raise ValueError("--endpoint must be a LAN IPv4 address and port") from error
    a, b, _, _ = address.packed
    if (a in (0, 127) or a >= 224 or address.is_link_local or
            (a == 100 and 64 <= b <= 127) or (a == 198 and b in (18, 19)) or
            any(address in ipaddress.IPv4Network(net) for net in ("192.0.2.0/24", "198.51.100.0/24", "203.0.113.0/24"))):
        raise ValueError("--endpoint must be a reachable public or RFC 1918 IPv4 address and port")
    if not re.fullmatch(r"[A-Za-z0-9._-]{1,64}", host_id or ""):
        raise ValueError("--host-id must match [A-Za-z0-9._-]{1,64}")
    state = root / "host-state"
    return {
        "mode": "local_runner", "host_id": host_id, "listen": endpoint,
        "certificate": str(state / "tls.crt"), "private_key": str(state / "tls.key"),
        "host_signing_key": str(state / "host.seed"), "journal_dir": str(state / "journal"),
        "storage": str(state), "admin_socket": str(state / "admin.sock"),
        "local_runner": {
            "platform": PLATFORM, "accounts": accounts,
            "job_channel": str(channels(root) / "jobs.sock"),
            "event_channel": str(channels(root) / "events.sock"),
            "admin_channel": str(channels(root) / "admin.sock"),
            # Written only when asked for: the broker must accept the flag first.
            **({"report_reservation": True} if report_reservation else {}),
        },
    }


def trusted_directory(path, *, create=False):
    for parent in reversed([path, *path.parents]):
        if create:
            parent.mkdir(mode=0o755, exist_ok=True)
        try:
            info = parent.lstat()
        except FileNotFoundError:
            continue
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise ValueError(f"must be a root-owned directory not writable by group or others: {parent}")


def preflight(root, args):
    config = host_config(root, args.account, args.endpoint, args.host_id,
                         getattr(args, "report_reservation", False))
    if args.motor_host is None or not args.motor_host.is_file():
        raise ValueError("install requires --motor-host pointing at the motor-host binary")
    trusted_directory(root)
    path = root / "host.json"
    installed = os.path.lexists(path)
    if installed:
        trusted_config(path)
        if json.loads(path.read_text())["host_id"] != config["host_id"]:
            raise ValueError("--host-id differs from the enrolled host identity")
    if any(os.path.lexists(key) != installed for key in key_paths(config)):
        raise ValueError("incomplete motor-host enrollment; restore its configuration and keys before retrying")
    return config


def trusted_config(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise ValueError("host.json must be a root-owned regular file")


def create_account(run):
    editor = "/usr/sbin/dseditgroup"
    try:
        group = grp.getgrnam(GROUP)
    except KeyError:
        run(editor, "-o", "create", GROUP)
        group = grp.getgrnam(GROUP)
    if group.gr_gid == 0 or set(group.gr_mem) - {"motor", ACCOUNT}:
        raise ValueError(f"{GROUP} must be dedicated to motor and motorhost")
    try:
        account = pwd.getpwnam(ACCOUNT)
    except KeyError:
        used = {entry.pw_uid for entry in pwd.getpwall()}
        uid = next((value for value in range(200, 400) if value not in used), None)
        if uid is None:
            raise ValueError("no free system uid for motorhost")
        dscl = "/usr/bin/dscl"
        record = "/Users/" + ACCOUNT
        run(dscl, ".", "-create", record)
        for key, value in {"UniqueID": str(uid), "PrimaryGroupID": str(group.gr_gid),
                           "NFSHomeDirectory": "/var/empty", "UserShell": "/usr/bin/false",
                           "RealName": "Motor broker host", "Password": "*", "IsHidden": "1"}.items():
            run(dscl, ".", "-create", record, key, value)
        account = pwd.getpwnam(ACCOUNT)
    if (account.pw_uid in (0, pwd.getpwnam("motor").pw_uid) or
            account.pw_shell != "/usr/bin/false" or "admin" in run("/usr/bin/id", "-Gn", ACCOUNT).split()):
        raise ValueError("motorhost must be a dedicated non-admin system account without a login shell")
    for member in ("motor", ACCOUNT):
        run(editor, "-o", "edit", "-a", member, "-t", "user", GROUP)
    return account, group.gr_gid


def owned_directory(path, uid, gid, mode):
    path.mkdir(mode=mode, exist_ok=True)
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fchown(fd, uid, gid)
        os.fchmod(fd, mode)
    finally:
        os.close(fd)


def daemon(binary, config, state):
    # The host agent logs to stderr; keep it in its own private state folder,
    # so a failing agent leaves a record an operator can read. The agent keeps
    # a log of this name within 10 MiB and one older copy beside it.
    log = str(Path(state) / "motor-host.log")
    return {"Label": LABEL, "UserName": ACCOUNT, "InitGroups": True,
            "ProgramArguments": [str(binary), str(config)], "RunAtLoad": True,
            "KeepAlive": True, "Umask": 0o077,
            "StandardOutPath": log, "StandardErrorPath": log}


def stop(run):
    target = "system/" + LABEL
    if subprocess.run(["/bin/launchctl", "print", target], capture_output=True).returncode == 0:
        run("/bin/launchctl", "bootout", target)


def key_paths(config):
    return [Path(config[field]) for field in ("host_signing_key", "private_key", "certificate")]


def stage(staging, source, config, run, private_write):
    """Have the new motor-host check its new settings while the installed one still runs."""
    host, group = create_account(run)
    binary, path = staging / "motor-host", staging / "host.json"
    private_write(binary, source.read_bytes())
    binary.chmod(0o755)
    private_write(path, (json.dumps(config, indent=2) + "\n").encode())
    path.chmod(0o644)
    run("/usr/bin/sudo", "-n", "-u", ACCOUNT, "--", binary, "check-config", path)
    return host, group


def install(root, staging, host, group, runner, config, run, private_write):
    stop(run)
    owned_directory(channels(root), runner.pw_uid, group, 0o750)
    owned_directory(Path(config["storage"]), host.pw_uid, host.pw_gid, 0o700)
    binary, path = root / "motor-host", root / "host.json"
    os.replace(staging / "motor-host", binary)
    os.replace(staging / "host.json", path)
    as_host = ("/usr/bin/sudo", "-n", "-u", ACCOUNT, "--", binary)
    present = [os.path.lexists(key) for key in key_paths(config)]
    if all(present):
        registration = run(*as_host, "show-enrollment", path, "--endpoint", config["listen"])
    elif any(present):
        raise ValueError("incomplete motor-host keys; restore the enrolled identity before retrying")
    else:
        registration = run(*as_host, "keygen", "--config", path, "--endpoint", config["listen"])
    private_write(PLIST, plistlib.dumps(daemon(binary, path, config["storage"])))
    PLIST.chmod(0o644)
    return host.pw_uid, registration


def runner_flags(root, uid):
    return ["--vm-tenant-channels", str(channels(root)), "--vm-tenant-host", str(uid)]
