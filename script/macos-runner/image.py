#!/usr/bin/env python3
"""Restore, provision, measure and seal a macOS image using our VM helper."""

import argparse
import copy
from contextlib import contextmanager
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time

from download import fetch
import parity
import pinlock
import guest_services

HERE = Path(__file__).resolve().parent
REPOSITORY = HERE.parent.parent
REMOTE = "/Users/motorbuild/motor-image-build"
IMAGE_FILES = ("disk.img", "auxiliary-storage", "hardware-model", "machine-identifier")
AGENT = "/opt/motor/bin/motor-macagent"
TCC_SERVICES = ("kTCCServiceSystemPolicyNetworkVolumes", "kTCCServiceSystemPolicyAllFiles")


def run(*args, **kwargs):
    return subprocess.run([str(arg) for arg in args], check=True, **kwargs)


def unmount(mount, attempts=10):
    # Right after codesign or a file copy, macOS can report the volume busy for
    # a moment while background services close their handles. Retry briefly
    # before failing; never force it, because a forced unmount of a writable
    # image could drop writes.
    for _ in range(attempts - 1):
        if subprocess.run(["/sbin/umount", str(mount)], capture_output=True).returncode == 0:
            return
        time.sleep(1)
    run("/sbin/umount", mount)


@contextmanager
def mounted_data(disk, *, writable=False):
    attached = plistlib.loads(run("/usr/bin/hdiutil", "attach", "-nomount",
                                 "-readwrite" if writable else "-readonly", "-plist", disk,
                                 capture_output=True).stdout)
    devices = [row["dev-entry"] for row in attached["system-entities"] if "dev-entry" in row]
    device = next((value for value in devices if re.fullmatch(r"/dev/disk[0-9]+", value)), devices[0])
    mount = None
    try:
        apfs = plistlib.loads(run("/usr/sbin/diskutil", "apfs", "list", "-plist", capture_output=True).stdout)
        volumes = [volume["DeviceIdentifier"] for container in apfs["Containers"]
                   if container["PhysicalStores"] and all("/dev/" + store["DeviceIdentifier"] in devices
                                                         for store in container["PhysicalStores"])
                   for volume in container["Volumes"] if "Data" in volume.get("Roles", [])]
        if len(volumes) != 1:
            raise ValueError("sealed image must have exactly one APFS Data volume")
        mount = Path(tempfile.mkdtemp(prefix="motor-image-data-"))
        run("/sbin/mount_apfs", "-o", "nobrowse" if writable else "nobrowse,rdonly", "/dev/" + volumes[0], mount)
        try:
            yield mount
        finally:
            unmount(mount)
    finally:
        try:
            run("/usr/bin/hdiutil", "detach", device)
        finally:
            if mount is not None:
                # Never recursively clean a mount point: a failed detach may leave guest data there.
                mount.rmdir()


def agent_requirement(mount):
    result = run("/usr/bin/codesign", "-d", "-r-", mount / AGENT.lstrip("/"),
                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    requirements = re.findall(r"^#* *designated => (.+)$", result.stdout, re.MULTILINE)
    if len(requirements) != 1 or not requirements[0].strip():
        raise ValueError("installed guest agent has no designated code-signing requirement")
    return requirements[0].strip()


def grant_agent_access(disk, lock_build_account=False):
    # macOS treats virtiofs as a network volume. Without TCC grants, file reads
    # and directory listings fail for the agent and its job children, even as root.
    # SIP protects TCC.db in a running guest, so bind offline grants to the installed signature.
    with mounted_data(disk, writable=True) as mount:
        if lock_build_account:
            # The build account is the volume's Secure Token holder, so the
            # running guest can't change its authentication authority; finalize
            # disables it here in the stopped image and checks the record
            # before granting anything. Without the flag the account is left as
            # it is: `agent-swap` (the offline guest-agent update) checks it
            # separately and changes it only when asked to.
            disable_build_account(mount)
            require_locked_build_account(mount)
        requirement = agent_requirement(mount)
        database = mount / "Library/Application Support/com.apple.TCC/TCC.db"
        if not database.is_file():
            raise ValueError("sealed image has no system TCC database")
        with tempfile.TemporaryDirectory(prefix="motor-agent-requirement-") as directory:
            source, binary = Path(directory) / "agent.req", Path(directory) / "agent.csreq"
            source.write_text(requirement + "\n")
            run("/usr/bin/csreq", "-r", source, "-b", binary)
            blob = binary.read_bytes()
            if not blob:
                raise ValueError("installed guest agent has an empty compiled requirement")
        sql = "BEGIN IMMEDIATE;\n"
        for service in TCC_SERVICES:
            sql += ("INSERT OR REPLACE INTO access "
                    "(service, client, client_type, auth_value, auth_reason, auth_version, csreq, flags, last_modified) "
                    f"VALUES ('{service}', '{AGENT}', 1, 2, 4, 1, X'{blob.hex()}', 0, "
                    "CAST(strftime('%s','now') AS INTEGER));\n")
        run("/usr/bin/sqlite3", "-bail", database, sql + "COMMIT;")
        run("/bin/sync")
    return {"services": list(TCC_SERVICES), "requirement": requirement}


def verify_ipsw(path, pin):
    if path.stat().st_size != pin["size"] or parity.digest(path) != pin["sha256"]:
        raise ValueError("IPSW build " + pin["build"] + " size/SHA-256 differs")


def require_committed(path):
    relative = path.resolve().relative_to(REPOSITORY)
    run("git", "ls-files", "--error-unmatch", "--", relative, cwd=REPOSITORY, stdout=subprocess.DEVNULL)
    run("git", "diff", "--exit-code", "HEAD", "--", relative, cwd=REPOSITORY)


def ssh_options(args):
    if not re.fullmatch(r"motorbuild@[A-Za-z0-9][A-Za-z0-9.-]*", args.guest):
        raise ValueError("--guest must be motorbuild@<guest-ip-or-host>")
    return ["-F", "/dev/null", "-o", "IdentitiesOnly=yes", "-o", "StrictHostKeyChecking=yes",
            "-o", "UserKnownHostsFile=" + str(args.known_hosts.resolve()), "-i", str(args.work / "build_key")]


def prepare_inputs(args, manifest):
    inputs = args.work / "inputs"
    inputs.mkdir(exist_ok=True)
    for name, spec in manifest["sources"].items():
        fetch(spec["url"], inputs / name, spec["sha256"], args.measure)
    for tool in manifest["cargo_installs"]:
        if "git" in tool:
            fetch(tool["source"]["url"], inputs / ("cargo-" + tool["rev"]), tool["source"]["sha256"], args.measure)
    commit = manifest["agent"]["commit"]
    if not re.fullmatch(r"[a-f0-9]{40}", commit):
        raise ValueError("agent source needs a full pinned commit")
    with (inputs / "agent.tar").open("wb") as stream:
        run("git", "archive", "--format=tar", commit, cwd=REPOSITORY, stdout=stream)
    (inputs / "agent.commit").write_text(commit + "\n")
    return inputs


def provision(args, manifest):
    if args.measure:
        parity.validate_rebuild_pins(manifest, required=True)
    else:
        pinlock.require_ready(manifest, require_rebuild=True)
        require_committed(args.manifest)
    if args.clt_label:
        if not args.measure and args.clt_label != manifest["clt"]["softwareupdate_label"]:
            raise ValueError("CLT update label differs from reviewed pin")
        manifest["clt"]["softwareupdate_label"] = args.clt_label
    if manifest["clt"]["softwareupdate_label"] == pinlock.PENDING:
        raise ValueError("measure with --clt-label from softwareupdate --list in the guest")
    options = ssh_options(args)
    inputs = prepare_inputs(args, manifest)
    recipe = args.work / "recipe"
    recipe.mkdir(exist_ok=False)
    for name in ("guest.py", "guest_services.py", "guest-services-off.txt", "parity.py", "pinlock.py", "bootstrap.sh"):
        shutil.copyfile(HERE / name, recipe / name)
    (recipe / "toolchain.json").write_text(json.dumps(manifest, indent=2) + "\n")
    run("/usr/bin/ssh", *options, args.guest, "test ! -e " + REMOTE + " && mkdir -m 700 " + REMOTE)
    run("/usr/bin/scp", *options, "-r", recipe, inputs, args.guest + ":" + REMOTE + "/")
    # shlex quotes the softwareupdate label, which includes spaces on some releases.
    import shlex
    command = "/bin/sh " + REMOTE + "/recipe/bootstrap.sh " + REMOTE + " " + shlex.quote(manifest["clt"]["softwareupdate_label"]) + (" measure" if args.measure else " reviewed")
    run("/usr/bin/ssh", *options, args.guest, command)
    with (args.work / "candidate.json").open("wb") as stream:
        run("/usr/bin/ssh", *options, args.guest, "sudo -n cat " + REMOTE + "/candidate.json", stdout=stream)
    with (args.work / "tools.tar").open("wb") as stream:
        run("/usr/bin/ssh", *options, args.guest, "sudo -n tar -cf - -C " + REMOTE + " tools", stdout=stream)
    reboot_for_service_policy(args, options)
    print("Measured candidate: " + str(args.work / "candidate.json"))
    print("NOT DEPLOYABLE: review candidate, mark release_status reviewed, commit lock; then seal this measured image.")


def reboot_for_service_policy(args, options):
    # Disable overrides affect the next boot, not already-running services.
    # Keep the build account/SSH route until seal has checked the new boot.
    ssh = ["/usr/bin/ssh", *options, "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", args.guest]
    command = "sudo -n /bin/launchctl print system >/dev/null && /usr/sbin/sysctl -n kern.bootsessionuuid"
    before = subprocess.check_output([*ssh, command], text=True, timeout=15).strip()
    if not re.fullmatch(r"[A-Fa-f0-9-]{36}", before):
        raise ValueError("cannot determine guest boot session before reboot")
    reboot = subprocess.run([*ssh, "sudo -n /sbin/shutdown -r now"], capture_output=True, text=True, timeout=30)
    if reboot.returncode not in (0, 255):
        raise ValueError("guest reboot failed: " + reboot.stderr)
    deadline = time.monotonic() + 300
    while time.monotonic() < deadline:
        try:
            ready = subprocess.run([*ssh, command], capture_output=True, text=True, timeout=15)
        except subprocess.TimeoutExpired:
            ready = None
        if ready is not None and ready.returncode == 0:
            after = ready.stdout.strip()
            if re.fullmatch(r"[A-Fa-f0-9-]{36}", after) and after != before:
                return
        time.sleep(2)
    raise ValueError("guest did not return on a new boot after applying service policy")


def seal(args, manifest):
    pinlock.require_ready(manifest, require_rebuild=True)
    parity.validate(manifest, json.loads((HERE.parent / "runner/toolchain.json").read_text()), require_rune=True)
    require_committed(args.manifest)
    options = ssh_options(args)
    # Sealing the measured VM avoids rebuilding native binaries into different bytes.
    candidate = json.loads((args.work / "candidate.json").read_text())
    reviewed = dict(manifest, release_status="pending review")
    if candidate != reviewed:
        raise ValueError("reviewed lock does not match this VM's measured candidate")
    run("/usr/bin/scp", *options, args.manifest, args.guest + ":" + REMOTE + "/recipe/toolchain.json")
    # Seal with this commit's guest code, not the copy uploaded when the guest
    # was provisioned, so a seal fix doesn't need a new measurement.
    run("/usr/bin/scp", *options, *(HERE / name for name in ("guest.py", "guest_services.py", "guest-services-off.txt", "parity.py", "pinlock.py")),
        args.guest + ":" + REMOTE + "/recipe/")
    result = subprocess.run(["/usr/bin/ssh", *options, args.guest,
                             "sudo -n /usr/bin/python3 " + REMOTE + "/recipe/guest.py seal --scratch " + REMOTE],
                            text=True, capture_output=True)
    marker = "MOTOR_SEALED " + parity.digest(args.manifest)
    if marker not in result.stdout.splitlines() or result.returncode not in (0, 255):
        raise ValueError("guest did not acknowledge Remote Login/key sealing: " + result.stderr)
    services = [line.removeprefix("MOTOR_GUEST_SERVICES ") for line in result.stdout.splitlines()
                if line.startswith("MOTOR_GUEST_SERVICES ")]
    if len(services) != 1:
        raise ValueError("guest did not report service seal outcomes")
    service_receipt = json.loads(services[0])
    guest_services.validate_receipt(service_receipt)
    (args.work / "guest-sealed.json").write_text(json.dumps({"manifest_sha256": parity.digest(args.manifest),
                                                          "remote_login": "Off", "guest_services": service_receipt}) + "\n")
    (args.work / "build_key").unlink()
    (args.work / "build_key.pub").unlink(missing_ok=True)
    print("Guest acknowledged seal and shutdown. Wait for the image-build helper to exit, then run finalize.")


def require_stopped(directory):
    for name in IMAGE_FILES:
        path = directory / name
        if path.is_symlink() or not path.is_file():
            raise ValueError("image must contain four regular files")
        result = subprocess.run(["/usr/sbin/lsof", "-t", "--", str(path)], capture_output=True)
        if result.returncode != 1 or result.stdout or result.stderr:
            raise ValueError("image still open, or lsof could not prove it stopped")


def write_seal(directory, manifest_sha256, ipsw, agent, tcc, guest_services=None):
    (directory / "agent.sha256").write_text(agent["sha256"] + "\n")
    files = {name: parity.digest(directory / name) for name in (*IMAGE_FILES, "agent.sha256")}
    metadata = {"manifest_sha256": manifest_sha256, "ipsw": ipsw, "agent": agent, "tcc": tcc, "files": files}
    if guest_services is not None:
        metadata["guest_services"] = guest_services
    (directory / "image.json").write_text(json.dumps(metadata, indent=2) + "\n")
    for path in directory.iterdir():
        path.chmod(0o444)
    directory.chmod(0o555)


def finalize(args, manifest):
    pinlock.require_ready(manifest, require_rebuild=True)
    require_committed(args.manifest)
    receipt = json.loads((args.work / "guest-sealed.json").read_text())
    guest_services.validate_receipt(receipt.get("guest_services", {}))
    if ({key: value for key, value in receipt.items() if key != "guest_services"}
            != {"manifest_sha256": parity.digest(args.manifest), "remote_login": "Off"}
            or (args.work / "build_key").exists()):
        raise ValueError("missing guest seal acknowledgement or build key still exists")
    require_stopped(args.image)
    tcc = grant_agent_access(args.image / "disk.img", lock_build_account=True)
    require_stopped(args.image)
    write_seal(args.image, parity.digest(args.manifest), manifest["ipsw"], manifest["agent"], tcc, receipt.get("guest_services"))
    print("Sealed read-only image; installed-daemon qualification is still required.")


def sealed_source(directory):
    inventory = {*IMAGE_FILES, "agent.sha256"}
    if directory.is_symlink() or not directory.is_dir() or directory.stat().st_mode & 0o222:
        raise ValueError("source must be a read-only sealed image directory")
    if {path.name for path in directory.iterdir()} != inventory | {"image.json"}:
        raise ValueError("source sealed image inventory differs")
    for name in (*inventory, "image.json"):
        path = directory / name
        if path.is_symlink() or not path.is_file() or path.stat().st_mode & 0o222:
            raise ValueError("source sealed image file is not regular and read-only: " + name)
    pin = json.loads((directory / "image.json").read_text())
    if set(pin["files"]) != inventory:
        raise ValueError("source sealed image digest inventory differs")
    for name, sha in pin["files"].items():
        if parity.digest(directory / name) != sha:
            raise ValueError("source sealed image digest differs: " + name)
    if (directory / "agent.sha256").read_text() != pin["agent"]["sha256"] + "\n":
        raise ValueError("source agent digest record differs")
    # Images sealed before offline TCC grants existed carry no record; the swap
    # grants the replacement agent either way. A record that is present must be valid.
    if "tcc" in pin and (pin["tcc"]["services"] != list(TCC_SERVICES)
                         or not pin["tcc"]["requirement"].strip()):
        raise ValueError("source TCC grant record is malformed")
    require_stopped(directory)
    return pin


def guest_path(mount, relative):
    relative = Path(relative)
    if relative.is_absolute() or ".." in relative.parts:
        raise ValueError("invalid guest path: " + str(relative))
    path = mount
    for part in relative.parts:
        path = path / part
        if path.is_symlink():
            raise ValueError("guest path must not contain symlinks: " + str(relative))
    return path


def require_locked_build_account(mount):
    node = "private/var/db/dslocal/nodes/Default/"
    account = guest_path(mount, node + "users/motorbuild.plist")
    if not account.exists():
        print("Source motorbuild account: absent")
        return
    user = plistlib.loads(account.read_bytes())
    group = guest_path(mount, node + "groups/admin.plist")
    membership = "unknown (admin.plist absent)"
    if group.exists():
        admin = plistlib.loads(group.read_bytes())
        direct = ("motorbuild" in admin.get("users", [])
                  or bool(set(user.get("generateduid", [])) & set(admin.get("groupmembers", []))))
        membership = "present" if direct else "no direct entry"
    print("Source motorbuild direct admin membership: " + membership)

    def refuse(reason):
        raise ValueError("source motorbuild is not provably locked: " + reason)

    problem = parity.build_account_lock_problem(user)
    if problem:
        refuse(problem)
    if user.get("home") != ["/Users/motorbuild"]:
        refuse("home must be /Users/motorbuild so SSH keys can be checked")
    ssh = guest_path(mount, "Users/motorbuild/.ssh")
    if ssh.exists() and (not ssh.is_dir() or any(ssh.iterdir())):
        refuse("home .ssh contains key files or other unreviewed SSH configuration")
    print("Source motorbuild account: locked (non-login shell, no enabled password authority, no SSH key files)")


def replace_agent(mount, binary, sha256):
    installed = guest_path(mount, AGENT.lstrip("/"))
    if not installed.is_file():
        raise ValueError("source has no installed guest agent")
    fd, name = tempfile.mkstemp(prefix=".motor-macagent-", dir=installed.parent)
    staged = Path(name)
    os.close(fd)
    try:
        shutil.copyfile(binary, staged)
        os.chown(staged, 0, 0)
        staged.chmod(0o555)
        if parity.digest(staged) != sha256:
            raise ValueError("replacement agent SHA-256 differs from reviewed pin")
        os.replace(staged, installed)
        if parity.digest(installed) != sha256:
            raise ValueError("installed agent SHA-256 differs from reviewed pin")
    finally:
        staged.unlink(missing_ok=True)


def disable_build_account(mount):
    """Disable a build account left by an older seal, in the swap's writable clone.

    Older seals set a non-login shell and the '*' password marker but kept the
    account's password hash, its enabled ShadowHash authority and its admin group
    membership. The account then still works for su and sudo with the password
    chosen in Setup Assistant. Deleting a local account offline could break
    volume ownership, so the account stays and every way in is removed instead.
    The swap runs this only on its staged clone; the source image is never written.
    """
    node = "private/var/db/dslocal/nodes/Default/"
    account = guest_path(mount, node + "users/motorbuild.plist")
    if not account.exists():
        return

    def rewrite(path, change):
        data = path.read_bytes()
        form = plistlib.FMT_BINARY if data.startswith(b"bplist") else plistlib.FMT_XML
        value = plistlib.loads(data)
        change(value)
        # Write in place to keep the file's owner and mode.
        path.write_bytes(plistlib.dumps(value, fmt=form))

    uids = []

    def lock(user):
        uids.extend(user.get("generateduid", []))
        user["authentication_authority"] = [";DisabledUser;"]
        user.pop("ShadowHashData", None)
        user["passwd"] = ["*"]
        user["shell"] = ["/usr/bin/false"]

    rewrite(account, lock)
    group = guest_path(mount, node + "groups/admin.plist")
    if group.exists():
        def leave(admin):
            admin["users"] = [name for name in admin.get("users", []) if name != "motorbuild"]
            admin["groupmembers"] = [uid for uid in admin.get("groupmembers", []) if uid not in uids]
        rewrite(group, leave)
    print("Disabled the legacy motorbuild account in the new image and removed its admin membership")


def check_tools_update(old, manifest):
    """Only add Go and the Intel standard library to the measured Arm image."""
    server = json.loads((HERE.parent / "runner/toolchain.json").read_text())
    parity.validate(old, server, require_rune=True)
    if parity.validate_rebuild_pins(old):
        raise ValueError("source image already includes Go")
    pinlock.require_ready(manifest, require_rebuild=True)
    parity.validate(manifest, server, require_rune=True)
    expected = copy.deepcopy(old)
    expected["agent"] = manifest["agent"]
    expected["sources"]["go"] = parity.GO_SOURCE
    for name in parity.GO_TOOLS:
        expected["tools"][name] = manifest["tools"][name]
    expected["job_environment_by_role"]["macos"] = parity.rebuild_environment()
    chain = expected["rust_toolchains"][parity.REBUILD_RUST]
    chain["targets"].append(parity.INTEL_TARGET)
    chain["components"] = sorted([*chain["components"], parity.INTEL_STD])
    chain["sha256"] = manifest["rust_toolchains"][parity.REBUILD_RUST]["sha256"]
    if manifest != expected:
        raise ValueError("tools-swap would change unrelated image pins")


def seal_tool(path, mode):
    os.chown(path, 0, 0)
    path.chmod(mode)
    info = path.stat()
    if (info.st_uid, info.st_gid, stat.S_IMODE(info.st_mode)) != (0, 0, mode):
        raise ValueError("incorrect installed tool ownership or permissions: " + str(path))


def seal_tree(root):
    # A guest tree digest covers names and bytes, not write permissions. Neither
    # distribution needs links within its new subtree.
    for parent, directories, files in os.walk(root, onerror=parity.raise_walk_error):
        for name in directories + files:
            path = Path(parent) / name
            mode = path.lstat().st_mode
            if stat.S_ISREG(mode):
                seal_tool(path, 0o555 if mode & 0o111 else 0o444)
            elif not stat.S_ISDIR(mode):
                raise ValueError("unexpected tool file type: " + str(path))
        seal_tool(Path(parent), 0o555)


def install_tools(mount, args, old, manifest):
    import guest
    check_tools_update(old, manifest)
    prefix = guest_path(mount, "opt/motor")
    guest_path(prefix, "bin")
    chain = guest_path(prefix, "rustup/toolchains/" + parity.REBUILD_RUST)
    lib = guest_path(chain, "lib/rustlib")
    if parity.tree_digest(chain) != old["rust_toolchains"][parity.REBUILD_RUST]["sha256"]:
        raise ValueError("installed Rust 1.100.0 differs from source lock")
    target = parity.INTEL_TARGET
    record = "manifest-" + parity.INTEL_STD
    if any(os.path.lexists(lib / name) for name in (target, record)):
        raise ValueError("Intel target must be new")
    # Rustup runs separately as the operator. Copy only its three installation
    # records and the new target, never a compiler or program from the host.
    source = guest_path(args.rustlib, target + "/lib")
    if not source.is_dir() or not any(source.glob("libstd-*.rlib")):
        raise ValueError("missing Intel standard library")
    # Do not import extended permissions, links or special files from the
    # staging directory. The standard library has a flat lib/ directory.
    dest_lib = lib / target / "lib"
    dest_lib.mkdir(parents=True)
    for path in source.iterdir():
        mode = path.lstat().st_mode
        if not stat.S_ISREG(mode):
            raise ValueError("unexpected Intel library file type: " + str(path))
        dest = dest_lib / path.name
        with dest.open("xb") as stream, path.open("rb") as src:
            shutil.copyfileobj(src, stream)
        seal_tool(dest, 0o555 if mode & 0o111 else 0o444)
    seal_tool(dest_lib, 0o555)
    seal_tool(lib / target, 0o555)
    for name in (record, "components", "multirust-config.toml"):
        src = guest_path(args.rustlib, name)
        if not src.is_file():
            raise ValueError("missing Rust installation record: " + name)
        dest = guest_path(lib, name)
        with tempfile.NamedTemporaryFile(dir=lib, delete=False) as staged, src.open("rb") as stream:
            shutil.copyfileobj(stream, staged)
        seal_tool(Path(staged.name), 0o444)
        os.replace(staged.name, dest)
    if parity.tree_digest(chain) != manifest["rust_toolchains"][parity.REBUILD_RUST]["sha256"]:
        raise ValueError("installed Rust tree differs from reviewed Intel pin")
    guest.install_go(args.go_archive, prefix=prefix)
    seal_tree(prefix / "go")
    for name in parity.GO_TOOLS:
        binary = prefix / "go/bin" / name
        if (os.readlink(prefix / "bin" / name) != "../go/bin/" + name
                or (prefix / "bin" / name).lstat().st_mode & 0o444 != 0o444
                or stat.S_IMODE(binary.stat().st_mode) != 0o555
                or parity.digest(binary) != manifest["tools"][name]["sha256"]):
            raise ValueError("installed Go tool differs from reviewed pin: " + name)


def swap_guest(mount, args, manifest, source):
    if getattr(args, "disable_legacy_build_account", False):
        disable_build_account(mount)
    require_locked_build_account(mount)
    prefix = guest_path(mount, "opt/motor")
    lock = guest_path(mount, "opt/motor/toolchain.json")
    seal_receipt = guest_path(mount, "opt/motor/sealed.json")
    agent_marker = guest_path(mount, "opt/motor/agent.sha256")
    installed = guest_path(mount, AGENT.lstrip("/"))
    old = json.loads(lock.read_text())
    pinlock.require_ready(old)
    if (parity.digest(lock) != source["manifest_sha256"]
            or old["ipsw"] != source["ipsw"] or old["agent"] != source["agent"]):
        raise ValueError("source guest lock differs from sealed metadata")
    tools = getattr(args, "operation", None) == "tools-swap"
    if not tools and dict(old, agent=manifest["agent"]) != manifest:
        raise ValueError("agent-swap permits only agent changes to the manifest")
    if parity.digest(installed) != source["agent"]["sha256"]:
        raise ValueError("source installed agent digest differs")
    if agent_marker.read_text() != source["agent"]["sha256"] + "\n":
        raise ValueError("source guest agent digest record differs")
    if "tcc" in source and agent_requirement(mount) != source["tcc"]["requirement"]:
        raise ValueError("source installed requirement differs from sealed TCC grant")
    receipt = json.loads(seal_receipt.read_text())
    expected_receipt = {"manifest_sha256": source["manifest_sha256"], "agent_sha256": source["agent"]["sha256"], "remote_login": "Off"}
    if "guest_services" in source:
        expected_receipt["guest_services"] = source["guest_services"]
    if receipt != expected_receipt:
        raise ValueError("source guest seal receipt differs")
    if tools:
        install_tools(mount, args, old, manifest)
    replace_agent(mount, args.agent, manifest["agent"]["sha256"])
    expected_receipt.update(manifest_sha256=parity.digest(args.manifest), agent_sha256=manifest["agent"]["sha256"])
    for name, payload in (("toolchain.json", args.manifest.read_bytes()),
                          ("agent.sha256", (manifest["agent"]["sha256"] + "\n").encode()),
                          ("sealed.json", (json.dumps(expected_receipt) + "\n").encode())):
        path = prefix / name
        path.chmod(0o644)
        path.write_bytes(payload)
        path.chmod(0o444)
    run("/bin/sync")


def agent_swap(args, manifest):
    pinlock.require_ready(manifest)
    require_committed(args.manifest)
    if args.agent.is_symlink() or not args.agent.is_file() or parity.digest(args.agent) != manifest["agent"]["sha256"]:
        raise ValueError("replacement agent SHA-256 differs from reviewed pin")
    source = sealed_source(args.source)
    if args.destination.resolve().is_relative_to(args.source.resolve()):
        raise ValueError("destination must be outside the sealed source directory")
    if args.destination.exists() or args.destination.is_symlink():
        raise ValueError("destination already exists")
    staging = Path(tempfile.mkdtemp(prefix="." + args.destination.name + "-", dir=args.destination.parent))
    try:
        for name in IMAGE_FILES:
            run("/bin/cp", "-c", args.source / name, staging / name)
            if parity.digest(staging / name) != source["files"][name]:
                raise ValueError("cloned image digest differs: " + name)
            (staging / name).chmod(0o600)
        with mounted_data(staging / "disk.img", writable=True) as mount:
            swap_guest(mount, args, manifest, source)
        tcc = grant_agent_access(staging / "disk.img")
        require_stopped(staging)
        write_seal(staging, parity.digest(args.manifest), source["ipsw"], manifest["agent"], tcc, source.get("guest_services"))
        if args.destination.exists() or args.destination.is_symlink():
            raise ValueError("destination already exists")
        staging.rename(args.destination)
    finally:
        if staging.exists():
            staging.chmod(0o700)
            shutil.rmtree(staging)
    print("Swapped and sealed read-only image; installed-daemon qualification is still required.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", choices=("key", "restore", "boot", "provision", "seal", "finalize", "agent-swap", "tools-swap"))
    parser.add_argument("--manifest", type=Path, default=HERE / "toolchain.json")
    parser.add_argument("--work", type=Path)
    parser.add_argument("--from", dest="source", type=Path)
    parser.add_argument("--to", dest="destination", type=Path)
    parser.add_argument("--agent", type=Path)
    parser.add_argument("--go-archive", type=Path)
    parser.add_argument("--rustlib", type=Path, help="staged Rust 1.100.0 lib/rustlib after adding the Intel target")
    parser.add_argument("--image", type=Path)
    parser.add_argument("--ipsw", type=Path)
    parser.add_argument("--vm-helper", type=Path)
    parser.add_argument("--guest")
    parser.add_argument("--known-hosts", type=Path)
    parser.add_argument("--clt-label")
    parser.add_argument("--measure", action="store_true")
    parser.add_argument("--disable-legacy-build-account", action="store_true",
                        help="agent-swap only: disable an older seal's build account in the new image")
    args = parser.parse_args()
    # Everything written into the image must be readable for the job account, also
    # when the caller's umask is strict. On macOS that includes symbolic links:
    # reading where one points needs read permission on the link itself.
    os.umask(0o022)
    if sys.platform != "darwin":
        parser.error("image operations require a dedicated macOS VM host")
    swap = args.operation in ("agent-swap", "tools-swap")
    if args.operation == "tools-swap":
        if not args.go_archive or not args.rustlib or args.disable_legacy_build_account:
            parser.error("tools-swap needs --go-archive, --rustlib and a locked build account")
    elif args.go_archive or args.rustlib:
        parser.error("--go-archive and --rustlib are only for tools-swap")
    if not swap:
        if not args.work:
            parser.error(args.operation + " needs --work")
        args.work = args.work.resolve()
        args.work.mkdir(parents=True, exist_ok=True)
    manifest = json.loads(args.manifest.read_text())
    if swap:
        if not args.source or not args.destination or not args.agent:
            parser.error(args.operation + " needs --from --to --agent")
        agent_swap(args, manifest)
    elif args.operation == "key":
        run("/usr/bin/ssh-keygen", "-t", "ed25519", "-N", "", "-f", args.work / "build_key", "-C", "motor-image-build-only")
        print("Authorize only build_key.pub in the disposable guest; never authorize it on the host.")
    elif args.operation in ("restore", "boot"):
        if not args.vm_helper or not args.image or (args.operation == "restore" and not args.ipsw):
            parser.error("restore/boot need --vm-helper --image; restore also needs --ipsw")
        run("/usr/bin/codesign", "--force", "--sign", "-", "--entitlements", HERE / "virtualization.entitlements", args.vm_helper)
        if args.operation == "restore":
            verify_ipsw(args.ipsw, manifest["ipsw"])
            # Loading a restore image talks to the Virtualization installation
            # service, which refuses a process without the virtualization
            # entitlement, so the interpreted `swift script` can't do it.
            prepare = args.work / "prepare-image"
            run("/usr/bin/swiftc", "-O", HERE / "prepare-image.swift", "-o", prepare)
            run("/usr/bin/codesign", "--force", "--sign", "-", "--entitlements", HERE / "virtualization.entitlements", prepare)
            run(prepare, args.ipsw, args.image)
        run(args.vm_helper, "image-build", args.image, *([args.ipsw] if args.operation == "restore" else []))
    elif args.operation == "finalize":
        if not args.image:
            parser.error("finalize needs --image")
        finalize(args, manifest)
    else:
        if not args.guest or not args.known_hosts:
            parser.error("provision/seal need --guest and --known-hosts")
        provision(args, manifest) if args.operation == "provision" else seal(args, manifest)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print("image build refused: " + str(error), file=sys.stderr)
        sys.exit(1)
