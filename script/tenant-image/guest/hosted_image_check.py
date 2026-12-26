#!/usr/bin/python3
"""Check root filesystem and service isolation inside a booted guest."""

import errno
import grp
import json
import os
from pathlib import Path
import pwd
import subprocess
import tempfile


def mounts(text):
    result = {}
    for line in text.splitlines():
        before, after = line.split(" - ", 1)
        fields, filesystem = before.split(), after.split()
        result[fields[4]] = (filesystem[0], set(fields[5].split(",")))
    return result


def run(*args):
    return subprocess.check_output(args, text=True).strip()


def check_accounts():
    uids = set()
    for name in ("motor-job", "motor-cache", "motor-setup"):
        user = pwd.getpwnam(name)
        if user.pw_uid == 0 or user.pw_shell != "/usr/sbin/nologin":
            raise ValueError(f"unsafe job/cache/setup account: {name}")
        uids.add(user.pw_uid)
    if len(uids) != 3:
        raise ValueError("the job, cache and setup accounts share a user id")
    # It installs packages for projects nobody has checked, so it may share no
    # group with the runner or the job.
    user = pwd.getpwnam("motor-setup")
    group = grp.getgrgid(user.pw_gid)
    if group.gr_name != "motor-setup" or [name for name in group.gr_mem if name != "motor-setup"]:
        raise ValueError("motor-setup must have a primary group of its own")
    if set(os.getgrouplist("motor-setup", user.pw_gid)) != {user.pw_gid}:
        raise ValueError("motor-setup must be in no other group")


def check():
    table = mounts(Path("/proc/self/mountinfo").read_text())
    if table["/"][0] != "overlay" or "rw" not in table["/"][1]:
        raise ValueError("guest root must be a writable overlay")
    if table["/.lower"][0] != "ext4" or "ro" not in table["/.lower"][1]:
        raise ValueError("image lower must be read-only ext4")
    if table["/overlay"][0] != "tmpfs":
        raise ValueError("overlay upper must reside in tmpfs")
    size = os.statvfs("/overlay")
    if size.f_blocks * size.f_frsize != 1024**3:
        raise ValueError("overlay upper must be limited to 1 GiB")
    if Path("/proc/1/comm").read_text().strip() != "systemd":
        raise ValueError("systemd must be PID 1")
    check_accounts()
    for service in ("motor-net-rules", "motor-tenant-agent"):
        if run("systemctl", "is-active", service) != "active":
            raise ValueError(f"inactive service: {service}")
    rules = json.loads(run("nft", "-j", "list", "table", "inet", "motor_net"))
    if not any("rule" in item for item in rules["nftables"]):
        raise ValueError("motor_net has no rules")
    with tempfile.NamedTemporaryFile(dir="/etc", prefix=".motor-image-probe-") as probe:
        probe.write(b"private RAM overlay\n")
        probe.flush()
        lower = Path("/.lower", probe.name.lstrip("/"))
        if lower.exists():
            raise ValueError("overlay write leaked into the image lower")
    try:
        with tempfile.NamedTemporaryFile(dir="/.lower", prefix=".motor-image-probe-"):
            pass
    except OSError as error:
        if error.errno != errno.EROFS:
            raise
    else:
        raise ValueError("image lower accepted a write")
    print("hosted image live inventory: 10 checks passed (overlay, read-only lower, tmpfs, size, "
          "PID 1, accounts, services, network, private writes, denied lower writes)")


if __name__ == "__main__":
    check()
