#!/usr/bin/env python3
"""Install or inspect the dedicated macOS VM runner (sudo from the operator account)."""

import argparse
import grp
import json
import os
from pathlib import Path
import plistlib
import pwd
import re
import secrets
import shutil
import stat
import subprocess
import sys
import tempfile
from typing import Optional
import uuid
from urllib.parse import urlsplit

import image as image_recipe
import hosted
import parity
import pinlock

HERE = Path(__file__).resolve().parent
LABEL = "io.cortexkit.motor.macos"
HOME = Path("/Users/motor")
PLIST = HOME / "Library/LaunchAgents" / (LABEL + ".plist")
LEGACY_PLIST = Path("/Library/LaunchDaemons/" + LABEL + ".plist")
PASSWORD = Path("/var/root/motor-autologin-password")
BACKUP = Path("/var/root/motor-autologin-backup.plist")
KCPASSWORD = Path("/etc/kcpassword")
LOGINWINDOW = "/Library/Preferences/com.apple.loginwindow"
AUTODISKMOUNT = "/Library/Preferences/SystemConfiguration/autodiskmount"
AUTOMOUNT_KEY = "AutomountDisksWithoutUserLogin"
CONFIG = Path("/Library/Application Support/Motor/macos")
SSHD = Path("/etc/ssh/sshd_config")
SSH_ROOT = Path("/etc/ssh/motor")
BEGIN = "# BEGIN motor macos runner"
END = "# END motor macos runner"
FLOOR = 20 * 1024 ** 3
DEFAULT_JOB_VMS = 1
ENTITLEMENT = "com.apple.security.virtualization"
PROGRAMS = ("motor-runner", "motor-macvm")
HOLD_DIRECTORY = Path("/Users/Shared/motor-macos-hold")
GRANT_DIRECTORY = Path("/Users/Shared/motor-macos-grant")


def run(*args):
    return subprocess.run([str(arg) for arg in args], check=True, capture_output=True, text=True).stdout.strip()


def remove_block(text):
    if BEGIN not in text and END not in text:
        return text
    if text.count(BEGIN) != 1 or text.count(END) != 1:
        raise ValueError("ambiguous managed sshd block; refusing to edit")
    start, end = text.index(BEGIN), text.index(END)
    if start == 0 or text[start - 1] != "\n" or end < start:
        raise ValueError("malformed managed sshd block")
    end += len(END)
    if text[end:end + 1] != "\n":
        raise ValueError("malformed managed sshd block terminator")
    return text[:start - 1] + text[end + 1:]


def remove_legacy_ssh():
    if SSH_ROOT.is_symlink():
        raise ValueError(f"refusing to remove symlink {SSH_ROOT}")
    if SSH_ROOT.exists() and not SSH_ROOT.is_dir():
        raise ValueError(f"expected a directory at {SSH_ROOT}")
    try:
        original = SSHD.read_bytes()
    except FileNotFoundError:
        original = b""
    updated = remove_block(original.decode(errors="surrogateescape")).encode(errors="surrogateescape")
    if updated != original:
        SSHD.write_bytes(updated)
        try:
            run("/usr/sbin/sshd", "-t", "-f", SSHD)
        except Exception:
            SSHD.write_bytes(original)
            raise
    if updated != original or SSH_ROOT.exists():
        # Older installs explicitly admitted motor through the Remote Login ACL.
        group_name = "com.apple.access_ssh"
        try:
            members = grp.getgrnam(group_name).gr_mem
        except KeyError:
            members = []
        if "motor" in members:
            run("/usr/sbin/dseditgroup", "-o", "edit", "-d", "motor", "-t", "user", group_name)
    if SSH_ROOT.exists():
        shutil.rmtree(SSH_ROOT)


def metrics_flags(endpoint=None, host_id=None):
    if endpoint is None and host_id is None:
        return []
    if not endpoint or not host_id:
        raise ValueError("metrics endpoint and host id must be supplied together")
    try:
        url = urlsplit(endpoint)
        valid = (re.fullmatch(r"https://[A-Za-z0-9.\-:\[\]]+/?", endpoint) and
                 url.hostname and url.path in ("", "/") and
                 (url.port is None or 1 <= url.port <= 65535))
    except ValueError:
        valid = False
    if not valid:
        raise ValueError("metrics endpoint must be an HTTPS origin")
    if not re.fullmatch(r"[A-Za-z0-9._-]{1,64}", host_id):
        raise ValueError("metrics host id must match [A-Za-z0-9._-]{1,64}")
    return ["--metrics-push", "--metrics-endpoint", endpoint, "--metrics-host-id", host_id]


def metrics_settings(argv):
    values = []
    for flag in ("--metrics-endpoint", "--metrics-host-id"):
        if flag not in argv:
            values.append(None)
        elif argv.count(flag) != 1 or argv.index(flag) + 1 >= len(argv):
            raise ValueError("invalid LaunchAgent metrics flag: " + flag)
        else:
            values.append(argv[argv.index(flag) + 1])
    flags = metrics_flags(*values)
    if argv.count("--metrics-push") != bool(flags):
        raise ValueError("incomplete LaunchAgent metrics settings")
    return values


def metrics_report(argv):
    endpoint, host_id = metrics_settings(argv)
    return {"enabled": bool(endpoint), "endpoint": endpoint, "host_id": host_id,
            "flags": metrics_flags(endpoint, host_id)}


def installed_metrics_key():
    argv = plistlib.loads(PLIST.read_bytes())["ProgramArguments"]
    identity = []
    for flag in ("--instance", "--state-root"):
        if argv.count(flag) != 1 or argv.index(flag) + 1 >= len(argv):
            raise ValueError("LaunchAgent requires one " + flag)
        identity.extend([flag, argv[argv.index(flag) + 1]])
    print(run(*as_motor(argv[0], "metrics-key", *identity)).strip())


def stage_metrics(endpoint, host_id):
    flags = metrics_flags(endpoint, host_id)
    plist = plistlib.loads(PLIST.read_bytes())
    argv = plist["ProgramArguments"]
    metrics_settings(argv)
    clean = []
    index = 0
    while index < len(argv):
        if argv[index] == "--metrics-push":
            index += 1
        elif argv[index] in ("--metrics-endpoint", "--metrics-host-id"):
            index += 2
        else:
            clean.append(argv[index])
            index += 1
    plist["ProgramArguments"] = clean + flags
    private_write(PLIST, plistlib.dumps(plist))
    os.chown(PLIST, 0, 0)
    PLIST.chmod(0o644)
    print(json.dumps({"metrics": metrics_report(plist["ProgramArguments"]),
                      "status": "staged for next planned LaunchAgent reload or host restart; LaunchAgent was not stopped or started"}, indent=2))


def log_directory():
    return HOME / "Library/Logs/motor-runner"


def agent(runner, state_root, instance, vm_config, metrics_endpoint=None, metrics_host_id=None, data_volume=None,
          tenant_host_uid=None):
    # VM concurrency comes from vm.toml. Advertise 128 MiB returns with a
    # 2 GiB disk budget: returned files hold it for an hour after their job.
    plist = {
        "Label": LABEL, "LimitLoadToSessionType": "Aqua",
        "ProgramArguments": [str(runner), "serve", "--instance", instance,
                             "--state-root", str(state_root), "--backend", "macos-vm",
                             "--vm-config", str(vm_config), "--max-weight", "4",
                             "--return-chunked-max-bytes", "134217728",
                             "--return-budget-bytes", "2147483648",
                             *metrics_flags(metrics_endpoint, metrics_host_id)],
        "EnvironmentVariables": {"HOME": "/Users/motor", "PATH": "/usr/bin:/bin:/usr/sbin:/sbin"},
        "RunAtLoad": True, "KeepAlive": True, "Umask": 0o077,
        "StandardOutPath": str(state_root / "daemon.stdout"),
        "StandardErrorPath": str(state_root / "daemon.stderr"),
    }
    if tenant_host_uid is not None:
        plist["ProgramArguments"].extend(hosted.runner_flags(runner.parent, tenant_host_uid))
    if data_volume:
        # Runner::open recursively creates --state-root. A missing WorkingDirectory
        # must stop launchd before that creation can fall back to the internal disk.
        # This launchd behavior still needs an unmounted-disk test on a real host.
        plist["WorkingDirectory"] = str(state_root)
        # launchd opens these log files itself, before the runner starts, and
        # macOS privacy rules refuse launchd's open on an external volume even
        # when the runner has Full Disk Access ("Unable to open stdout path ...
        # Operation not permitted", exit 78). Keep them on the internal disk.
        plist["StandardOutPath"] = str(log_directory() / "daemon.stdout")
        plist["StandardErrorPath"] = str(log_directory() / "daemon.stderr")
    return plist


def plist_errors(plist):
    args = plist.get("ProgramArguments", [])
    errors = []
    if "UserName" in plist or "GroupName" in plist or plist.get("LimitLoadToSessionType") != "Aqua":
        errors.append("LaunchAgent must use the motor Aqua session without UserName/GroupName")
    if any(arg.startswith("--development") for arg in args):
        errors.append("LaunchAgent passes a development flag")
    if args.count("--backend") != 1 or args[args.index("--backend") + 1:args.index("--backend") + 2] != ["macos-vm"]:
        errors.append("LaunchAgent lacks --backend macos-vm")
    return errors


def private_write(path, data):
    # Keep recovery data intact on interrupted updates, and protect secrets before writing.
    if path.is_symlink():
        raise OSError("refusing to replace a symlink: " + str(path))
    fd, temporary = tempfile.mkstemp(prefix="." + path.name + ".", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as stream:
            os.fchmod(stream.fileno(), 0o600)
            os.fchown(stream.fileno(), 0, 0)
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        Path(temporary).unlink(missing_ok=True)


def kcpassword(password):
    key = bytes.fromhex("7D 89 52 23 D2 BC DD EA A3 B9 1F")
    data = password.encode("utf-8") + b"\0"
    data += b"\0" * (-len(data) % 12)
    return bytes(value ^ key[index % len(key)] for index, value in enumerate(data))


def preference(domain, key):
    # Exporting the domain distinguishes an absent key from a failed defaults read.
    try:
        values = plistlib.loads(run("/usr/bin/defaults", "export", domain, "-").encode())
    except subprocess.CalledProcessError:
        if not Path(domain + ".plist").exists():
            return None
        raise
    return values.get(key)


def auto_login_user():
    return preference(LOGINWINDOW, "autoLoginUser")


def configure_automount():
    backup = CONFIG / "autodiskmount-backup.plist"
    if not backup.exists():
        record = CONFIG / "install.json"
        if record.exists() and json.loads(record.read_text()).get("automount_managed"):
            raise ValueError("disk automount backup is missing; restore it before updating")
        previous = preference(AUTODISKMOUNT, AUTOMOUNT_KEY)
        private_write(backup, plistlib.dumps({} if previous is None else {AUTOMOUNT_KEY: previous}))
    run("/usr/bin/defaults", "write", AUTODISKMOUNT, AUTOMOUNT_KEY, "-bool", "true")


def restore_automount():
    backup = CONFIG / "autodiskmount-backup.plist"
    record = CONFIG / "install.json"
    installed = json.loads(record.read_text()) if record.exists() else {}
    if not backup.exists():
        if installed.get("automount_managed"):
            raise ValueError("disk automount backup is missing; restore it before uninstalling")
        return
    previous = plistlib.loads(backup.read_bytes())
    if AUTOMOUNT_KEY in previous:
        run("/usr/bin/defaults", "write", AUTODISKMOUNT, AUTOMOUNT_KEY,
            "-bool", "true" if previous[AUTOMOUNT_KEY] else "false")
    elif preference(AUTODISKMOUNT, AUTOMOUNT_KEY) is not None:
        run("/usr/bin/defaults", "delete", AUTODISKMOUNT, AUTOMOUNT_KEY)
    if record.exists():
        installed["automount_managed"] = False
        record.write_text(json.dumps(installed, indent=2) + "\n")
    backup.unlink()


def require_filevault_off():
    if run("/usr/bin/fdesetup", "status") != "FileVault is Off.":
        raise ValueError("FileVault must be off for motor auto-login; disable it before installing or checking")


def as_motor(*args):
    # macOS 27.2 refuses login-keychain operations that come from another
    # login's security session ("The user name or passphrase you entered is not
    # correct"), even with the right password, so run them in motor's session.
    uid = pwd.getpwnam("motor").pw_uid
    return ("/bin/launchctl", "asuser", str(uid), "/usr/bin/sudo", "-H", "-u", "motor", *args)


def secret_run(*args):
    # CalledProcessError includes argv, so never propagate it for password commands.
    result = subprocess.run([str(arg) for arg in args], capture_output=True)
    if result.returncode:
        raise ValueError("runner password/keychain setup failed (exit " + str(result.returncode) + ")")


def login_managed():
    record = CONFIG / "install.json"
    return record.exists() and json.loads(record.read_text()).get("auto_login_managed", False)


def configure_login(account):
    previous = auto_login_user()
    keychain = HOME / "Library/Keychains/login.keychain-db"
    if not BACKUP.exists():
        if login_managed():
            raise ValueError("auto-login backup is missing; restore it before updating")
        backup: dict[str, object] = {"keychain_ready": False}
        if previous is not None:
            backup["autoLoginUser"] = previous
        if KCPASSWORD.exists():
            backup["kcpassword"] = KCPASSWORD.read_bytes()
        if keychain.exists():
            backup["keychain"] = keychain.read_bytes()
        try:
            backup["default_keychain"] = run(*as_motor("/usr/bin/security", "default-keychain", "-d", "user")).strip('"')
        except subprocess.CalledProcessError:
            pass
        private_write(BACKUP, plistlib.dumps(backup))
    backup = plistlib.loads(BACKUP.read_bytes())
    if not PASSWORD.exists():
        if backup["keychain_ready"]:
            raise ValueError("saved motor auto-login password is missing; restore it before updating")
        private_write(PASSWORD, secrets.token_urlsafe(32).encode() + b"\n")
    password = PASSWORD.read_text().strip()
    if not password:
        raise ValueError("saved motor auto-login password is empty")
    private_write(PASSWORD, password.encode() + b"\n")
    secret_run("/usr/bin/dscl", ".", "-passwd", "/Users/motor", password)
    if not backup["keychain_ready"]:
        # A logged-in session keeps its login keychain open in securityd, which
        # writes that copy back over a replaced file, so the new keychain would
        # silently keep the old password.
        if has_gui_session(account):
            raise ValueError("motor is logged in; log it out (launchctl bootout " + gui_domain(account)
                             + ") before the first install creates its keychain")
        keychain.parent.mkdir(parents=True, exist_ok=True)
        os.chown(keychain.parent, account.pw_uid, account.pw_gid)
        keychain.unlink(missing_ok=True)
        secret_run(*as_motor("/usr/bin/security", "create-keychain", "-p", password, keychain))
        run(*as_motor("/usr/bin/security", "default-keychain", "-d", "user", "-s", keychain))
        backup["keychain_ready"] = True
        private_write(BACKUP, plistlib.dumps(backup))
    # Virtualization signs with a Secure Enclave key at VM start, even after idle periods.
    secret_run(*as_motor("/usr/bin/security", "unlock-keychain", "-p", password, keychain))
    run(*as_motor("/usr/bin/security", "set-keychain-settings", keychain))
    private_write(KCPASSWORD, kcpassword(password))
    run("/usr/bin/defaults", "write", LOGINWINDOW, "autoLoginUser", "-string", "motor")
    return previous != "motor"


def gui_domain(account):
    return "gui/" + str(account.pw_uid)


def has_gui_session(account):
    try:
        run("/bin/launchctl", "print", gui_domain(account))
        return True
    except subprocess.CalledProcessError:
        return False


def stop_jobs(account):
    for target in ("system/" + LABEL, gui_domain(account) + "/" + LABEL):
        result = subprocess.run(["/bin/launchctl", "bootout", target], capture_output=True)
        if result.returncode:
            try:
                run("/bin/launchctl", "print", target)
            except subprocess.CalledProcessError:
                continue
            raise ValueError("could not stop launchd job: " + target)
    LEGACY_PLIST.unlink(missing_ok=True)


def restore_login():
    if not BACKUP.exists():
        if PASSWORD.exists() or login_managed():
            raise ValueError("auto-login backup is missing; restore it before uninstalling")
        return
    backup = plistlib.loads(BACKUP.read_bytes())
    if auto_login_user() is not None:
        run("/usr/bin/defaults", "delete", LOGINWINDOW, "autoLoginUser")
    prior_motor = backup.get("autoLoginUser") == "motor"
    if "kcpassword" in backup and not prior_motor:
        private_write(KCPASSWORD, backup["kcpassword"])
    else:
        KCPASSWORD.unlink(missing_ok=True)
    if "autoLoginUser" in backup and not prior_motor:
        run("/usr/bin/defaults", "write", LOGINWINDOW, "autoLoginUser", "-string", backup["autoLoginUser"])
    account = pwd.getpwnam("motor")
    keychain = HOME / "Library/Keychains/login.keychain-db"
    keychain.unlink(missing_ok=True)
    if "keychain" in backup:
        private_write(keychain, backup["keychain"])
        os.chown(keychain, account.pw_uid, account.pw_gid)
    if backup.get("default_keychain"):
        run(*as_motor("/usr/bin/security", "default-keychain", "-d", "user", "-s", backup["default_keychain"]))
    else:
        # macOS refuses to clear a default that is unset or names a removed
        # file ("A default keychain could not be found"), as when the install's
        # keychain was the default and was just removed: nothing to clear then.
        try:
            run(*as_motor("/usr/bin/security", "default-keychain", "-d", "user"))
        except subprocess.CalledProcessError:
            pass
        else:
            run(*as_motor("/usr/bin/security", "default-keychain", "-d", "user", "-s"))
    # Revoke the installed credential without setting a guessable password or disabling the account.
    secret_run("/usr/bin/dscl", ".", "-passwd", "/Users/motor", secrets.token_urlsafe(32))
    # The data-protection keychain in Keychains/<host UUID>/ stays bound to the
    # password it was first unlocked with. After the rotation above nothing can
    # unlock it, and on macOS 27.2 a later install's keychain unlock then fails
    # ("passphrase ... not correct") even with the right password. It held only
    # VM signing keys made at each VM start, so remove it with the credential.
    for entry in (HOME / "Library/Keychains").glob("*"):
        if entry.is_dir() and not entry.is_symlink() and re.fullmatch(r"[0-9A-F]{8}(-[0-9A-F]{4}){3}-[0-9A-F]{12}", entry.name):
            shutil.rmtree(entry)
    if login_managed():
        record = CONFIG / "install.json"
        installed = json.loads(record.read_text())
        installed["auto_login_managed"] = False
        record.write_text(json.dumps(installed, indent=2) + "\n")
    PASSWORD.unlink(missing_ok=True)
    BACKUP.unlink()
    if prior_motor:
        print("Auto-login is now off because the previous auto-login user was motor. "
              "The operator can re-enable auto-login for their own account.")


def uninstall():
    remove_legacy_ssh()
    if hosted.PLIST.exists():
        hosted.stop(run)
        hosted.PLIST.unlink()
    try:
        stop_jobs(pwd.getpwnam("motor"))
    except KeyError:
        subprocess.run(["/bin/launchctl", "bootout", "system/" + LABEL], capture_output=True)
        LEGACY_PLIST.unlink(missing_ok=True)
    PLIST.unlink(missing_ok=True)
    restore_automount()
    restore_login()
    print("Removed runner jobs and any managed SSH state; restored login settings/keychain and revoked the saved motor password. "
          "Account, image and runner state are retained. Restart to leave the auto-login session; "
          "also restart before installing again, because macOS keeps motor's old keychain binding until then.")


def entitlement(binary):
    run("/usr/bin/codesign", "--verify", "--strict", binary)
    result = subprocess.run(["/usr/bin/codesign", "--display", "--entitlements", ":-", str(binary)],
                            check=True, capture_output=True)
    data = result.stdout
    if b"<?xml" not in data:
        data = result.stderr
    start = data.find(b"<?xml")
    end = data.find(b"</plist>", start)
    return start >= 0 and end >= 0 and plistlib.loads(data[start:end + len(b"</plist>")]).get(ENTITLEMENT) is True


def volume_info(path):
    # diskutil accepts a device or a mount point, not an arbitrary path such as
    # /Users (a firmlink into the data volume), so ask stat for the device the
    # path lives on first.
    device = subprocess.run(["/usr/bin/stat", "-f", "%Sd", str(path)],
                            check=True, capture_output=True, text=True).stdout.strip()
    return plistlib.loads(subprocess.run(["/usr/sbin/diskutil", "info", "-plist", device],
                                        check=True, capture_output=True).stdout)


def internal_volume(path):
    info = volume_info(path)
    return info.get("Internal") is True and info.get("FilesystemType") == "apfs"


def volume_errors(path, data_volume=None):
    ancestor = path
    while not ancestor.exists():
        ancestor = ancestor.parent
    if not data_volume:
        return [] if internal_volume(ancestor) else ["not on an internal APFS volume: " + str(path)]
    info = volume_info(ancestor)
    errors = []
    if info.get("FilesystemType") != "apfs":
        errors.append("data volume must be APFS; reformat the volume as APFS: " + str(path))
    if str(info.get("VolumeUUID", "")).upper() != data_volume.upper():
        errors.append("data volume UUID does not match " + data_volume + "; mount the recorded volume at " + str(path))
    mount = info.get("MountPoint")
    if not mount or not Path(mount).is_absolute() or not path.resolve().is_relative_to(Path(mount).resolve()):
        errors.append("data volume is not mounted at the requested path; mount it and use paths beneath its mount point: " + str(path))
    if info.get("GlobalPermissionsEnabled") is not True:
        errors.append("data volume ownership must be enabled; run sudo diskutil enableOwnership " + str(mount or "<mount point>"))
    if info.get("RemovableMedia") is not False:
        errors.append("data volume must not be removable media; use a fixed-media APFS disk: " + str(path))
    return errors


def installation_record():
    record = CONFIG / "install.json"
    installed = json.loads(record.read_text()) if record.exists() else None
    # Uninstall retains the inventory but restores login settings before a new install.
    if installed is not None and installed.get("auto_login_managed") is False:
        return None
    return installed


def data_volume_setting(requested, installed):
    recorded = installed.get("data_volume") if installed is not None else None
    if installed is not None and requested is not None and requested != recorded:
        raise ValueError("data volume cannot change on update; uninstall first, then install with --data-volume")
    return recorded if installed is not None else requested


def signing_team_setting(requested, installed):
    recorded = installed.get("signing_team") if installed is not None else None
    if installed is not None and requested is not None and requested != recorded:
        raise ValueError("signing team cannot change on update; uninstall first, then install with --signing-team")
    return recorded if installed is not None else requested


def team_identifier(binary):
    run("/usr/bin/codesign", "--verify", "--strict", binary)
    result = subprocess.run(["/usr/bin/codesign", "-dv", str(binary)], capture_output=True, text=True, check=True)
    for line in (result.stdout + result.stderr).splitlines():
        if line.startswith("TeamIdentifier="):
            team = line.split("=", 1)[1].strip()
            return None if team == "not set" else team
    return None


def operator_setting(requested, installed):
    recorded = installed.get("operator_account", "rentamac") if installed is not None else None
    if recorded and requested is not None and requested != recorded:
        raise ValueError("operator account differs from the recorded operator account; use that account")
    operator = recorded or requested
    if not operator:
        raise ValueError("first install requires --operator-account naming the invoking operator account")
    if os.environ.get("SUDO_USER") != operator:
        raise ValueError("install and updates must be invoked by the operator account using sudo")
    return operator


def tool_errors(tools, manifest):
    errors = []
    for name, spec in manifest["prep_tools"].items():
        path = tools / spec["path"]
        if not path.is_file() or path.is_symlink() or parity.digest(path) != spec["sha256"]:
            errors.append("pinned tool SHA-256 differs: " + name)
    return errors


def hold_window_setting(value):
    if value not in (None, "always") and (
        not re.fullmatch(r"(?:[01][0-9]|2[0-3]):[0-5][0-9]-(?:[01][0-9]|2[0-3]):[0-5][0-9]", value)
        or value[:5] == value[6:]
    ):
        raise ValueError("hold_window must be always or UTC HH:MM-HH:MM with distinct endpoints")
    return value


def job_vms_setting(value):
    if type(value) is not int or value not in (1, 2):
        raise ValueError("job_vms must be 1 or 2")
    return value


def build_disk_reserve_setting(value):
    if value is not None and (type(value) is not int or not 8 <= value <= 128):
        raise ValueError("build_disk_reserve_gib must be 8 to 128")
    return value


def vm_configuration(image, helper, tools, manifest, hold_window=None, *, job_vms: Optional[int] = DEFAULT_JOB_VMS,
                     build_disk_reserve_gib: Optional[int] = None):
    version = manifest["rust_toolchains"][manifest["rust_default"]]["rustc"]
    lines = ["image = " + json.dumps(str(image)), "helper = " + json.dumps(str(helper)),
             "toolchain_version = " + json.dumps(version)]
    if job_vms is not None:
        lines.append(f"job_vms = {job_vms_setting(job_vms)}")
    if build_disk_reserve_setting(build_disk_reserve_gib) is not None:
        lines.append(f"build_disk_reserve_gib = {build_disk_reserve_gib}")
    if hold_window_setting(hold_window) is not None:
        lines.append("hold_window = " + json.dumps(hold_window))
    for name, spec in manifest["prep_tools"].items():
        lines += ["", "[tools." + name + "]", "path = " + json.dumps(str(tools / spec["path"])),
                  "sha256 = " + json.dumps(spec["sha256"])]
    return "\n".join(lines) + "\n"


def image_errors(image, manifest_sha256):
    errors = []
    image_pin = json.loads((image / "image.json").read_text())
    if image_pin["manifest_sha256"] != manifest_sha256:
        errors.append("image was not sealed with the installed pin lock")
    for name, sha in image_pin["files"].items():
        path = image / name
        if (name not in ("disk.img", "auxiliary-storage", "hardware-model", "machine-identifier", "agent.sha256")
                or path.is_symlink() or parity.digest(path) != sha):
            errors.append("sealed image file differs: " + name)
        elif path.stat().st_mode & 0o222:
            errors.append("sealed image file is writable: " + name)
    if set(image_pin["files"]) != {"disk.img", "auxiliary-storage", "hardware-model", "machine-identifier", "agent.sha256"}:
        errors.append("sealed image inventory is incomplete")
    if image.stat().st_mode & 0o222:
        errors.append("sealed image directory is writable")
    grant = image_pin.get("tcc", {})
    if (not isinstance(grant, dict) or grant.get("services") != list(image_recipe.TCC_SERVICES)
            or not isinstance(grant.get("requirement"), str) or not grant["requirement"].strip()):
        errors.append("sealed image is missing the guest agent TCC grant record")
    elif not errors:
        with image_recipe.mounted_data(image / "disk.img") as mount:
            if image_recipe.agent_requirement(mount) != grant["requirement"]:
                errors.append("guest agent code-signing requirement differs from sealed TCC grant")
    return errors


def keychain_errors():
    keychain = HOME / "Library/Keychains/login.keychain-db"
    result = subprocess.run([str(arg) for arg in as_motor("/usr/bin/security", "show-keychain-info", keychain)],
                            capture_output=True, text=True)
    if result.returncode or "no-timeout" not in result.stdout + result.stderr:
        return ["runner login keychain must have no-timeout; rerun install"]
    return []


def check_install(state_root, image, instance, manifest, config=CONFIG, plist_path=PLIST,
                  metrics_endpoint=None, metrics_host_id=None,
                  data_volume=None):
    errors = []
    installed = json.loads((config / "install.json").read_text())
    try:
        data_volume = data_volume_setting(data_volume, installed)
    except ValueError as error:
        errors.append(str(error))
        data_volume = installed.get("data_volume")
    account = pwd.getpwnam("motor")
    try:
        require_filevault_off()
    except ValueError as error:
        errors.append(str(error))
    if auto_login_user() != "motor":
        errors.append("autoLoginUser must be motor; rerun install and restart")
    errors.extend(keychain_errors())
    if not has_gui_session(account):
        errors.append("motor has no Aqua login session (" + gui_domain(account) + "); restart for auto-login before --check")
    else:
        try:
            job = run("/bin/launchctl", "print", gui_domain(account) + "/" + LABEL)
            if not re.search(r"^\s*state = running\s*$", job, re.MULTILINE):
                errors.append("LaunchAgent is not running in " + gui_domain(account))
        except subprocess.CalledProcessError:
            errors.append("LaunchAgent is not loaded in " + gui_domain(account))
    storage_errors = []
    for path in (state_root, image):
        storage_errors.extend(volume_errors(path, data_volume))
    if data_volume and preference(AUTODISKMOUNT, AUTOMOUNT_KEY) is not True:
        storage_errors.append("external disks must mount without user login; rerun install to set " + AUTOMOUNT_KEY)
    if storage_errors:
        # Missing-volume remedies must survive even when the state/image paths are absent.
        return errors + storage_errors
    if shutil.disk_usage(state_root).free < FLOOR:
        errors.append("free space below 20 GiB")
    if installed["manifest_sha256"] != parity.digest(config / "toolchain.json"):
        errors.append("installed pin lock differs")
    helper = Path(installed["helper"])
    if not entitlement(helper):
        errors.append("VM helper lacks virtualization entitlement")
    plist = plistlib.loads(plist_path.read_bytes())
    errors.extend(plist_errors(plist))
    try:
        current_metrics = metrics_settings(plist.get("ProgramArguments", []))
    except ValueError as error:
        errors.append(str(error))
        current_metrics = [None, None]
    if metrics_endpoint is not None or metrics_host_id is not None:
        current_metrics = [metrics_endpoint, metrics_host_id]
    expected = agent(Path(installed["runner"]), state_root, instance, config / "vm.toml", *current_metrics,
                     data_volume=data_volume, tenant_host_uid=installed.get("tenant_host_uid"))
    if plist != expected:
        errors.append("LaunchAgent differs from installed configuration")
    if LEGACY_PLIST.exists():
        errors.append("legacy LaunchDaemon plist must be removed; rerun install")
    try:
        # Older installs omitted the setting from both files; the runner defaults to two.
        job_vms = job_vms_setting(installed["job_vms"]) if "job_vms" in installed else None
        if (config / "vm.toml").read_text() != vm_configuration(image, helper, state_root / "tools", manifest,
                                                               installed.get("hold_window"), job_vms=job_vms,
                                                               build_disk_reserve_gib=installed.get("build_disk_reserve_gib")):
            errors.append("VM configuration differs from installed pins")
    except ValueError as error:
        errors.append(str(error))
    socket = state_root / instance / "runner.sock"
    if not socket.exists():
        errors.append("runner socket is missing; wait for the Aqua LaunchAgent after restarting")
    else:
        metadata = socket.lstat()
        if not stat.S_ISSOCK(metadata.st_mode) or stat.S_IMODE(metadata.st_mode) != 0o600 or metadata.st_uid != account.pw_uid:
            errors.append("runner socket must be motor-owned mode 0600")
    errors.extend(tool_errors(state_root / "tools", manifest))
    errors.extend(image_errors(image, parity.digest(config / "toolchain.json")))
    return errors


def create_account():
    try:
        account = pwd.getpwnam("motor")
    except KeyError:
        used = {entry.pw_uid for entry in pwd.getpwall()}
        uid = next(value for value in range(501, 1000) if value not in used)
        run("/usr/bin/dscl", ".", "-create", "/Users/motor")
        for key, value in {"UniqueID": str(uid), "PrimaryGroupID": "20", "NFSHomeDirectory": "/Users/motor",
                           "UserShell": "/bin/sh", "RealName": "Motor VM runner", "Password": "*"}.items():
            run("/usr/bin/dscl", ".", "-create", "/Users/motor", key, value)
        account = pwd.getpwnam("motor")
    groups = run("/usr/bin/id", "-Gn", "motor").split()
    if account.pw_uid == 0 or "admin" in groups:
        raise ValueError("motor must be a dedicated non-admin account")
    Path("/Users/motor").mkdir(exist_ok=True)
    os.chown("/Users/motor", account.pw_uid, account.pw_gid)
    return account


def configure_hold_directories(runner_account):
    writer = pwd.getpwnam("ghrunner")
    for directory, account in ((HOLD_DIRECTORY, writer), (GRANT_DIRECTORY, runner_account)):
        directory.mkdir(mode=0o755, exist_ok=True)
        # Pin the directory before changing ownership; never follow a substituted symlink.
        descriptor = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            os.fchown(descriptor, account.pw_uid, account.pw_gid)
            os.fchmod(descriptor, 0o755)
        finally:
            os.close(descriptor)


def stage_programs(args, staging):
    """Copy the new runner and VM helper into `staging`, and refuse unusable ones."""
    if staging.exists():
        shutil.rmtree(staging)
    staging.mkdir()
    # The motorhost account runs its own staged program from here.
    staging.chmod(0o755)
    for name, source in zip(PROGRAMS, (args.runner, args.vm_helper)):
        shutil.copyfile(source, staging / name)
        (staging / name).chmod(0o755)
    if args.signing_team:
        # macOS ties privacy approvals, such as access to the external data
        # volume, to the program's signature. Binaries signed by one team keep
        # that approval across updates; an ad-hoc signature changes on every
        # build and asks again at the screen. So keep the team signature and
        # refuse binaries that lack it rather than re-signing them ad hoc.
        for name in PROGRAMS:
            team = team_identifier(staging / name)
            if team != args.signing_team:
                raise ValueError(name + " must be signed by team " + args.signing_team + ", not " + str(team))
    else:
        # Sign the copy that gets installed, on updates as well as the first install.
        run("/usr/bin/codesign", "--force", "--sign", "-", "--entitlements", HERE / "virtualization.entitlements", staging / "motor-macvm")
    if not entitlement(staging / "motor-macvm"):
        raise ValueError("signed helper lacks virtualization entitlement")


def install(args, manifest):
    pinlock.require_ready(manifest)
    require_filevault_off()
    host_config = hosted.preflight(CONFIG, args)
    previous = installation_record()
    job_vms = job_vms_setting(args.job_vms if args.job_vms is not None
                              else (previous or {}).get("job_vms", DEFAULT_JOB_VMS))
    reserve = getattr(args, "build_disk_reserve_gib", None)
    reserve = build_disk_reserve_setting(reserve if reserve is not None else (previous or {}).get("build_disk_reserve_gib"))
    args.hold_window = hold_window_setting(getattr(args, "hold_window", None) or
                                          (previous.get("hold_window") if previous is not None else "03:00-05:00"))
    args.data_volume = data_volume_setting(args.data_volume, previous)
    args.operator_account = operator_setting(args.operator_account, previous)
    args.signing_team = signing_team_setting(args.signing_team, previous)
    current_metrics = [None, None]
    if PLIST.exists():
        current_metrics = metrics_settings(plistlib.loads(PLIST.read_bytes()).get("ProgramArguments", []))
    if args.metrics_endpoint is not None or args.metrics_host_id is not None:
        current_metrics = [args.metrics_endpoint, args.metrics_host_id]
    server = json.loads((HERE.parent / "runner/toolchain.json").read_text())
    parity.validate(manifest, server)
    for path in (args.state_root, args.image):
        errors = volume_errors(path, args.data_volume)
        if errors:
            raise ValueError("; ".join(errors))
    if shutil.disk_usage(args.image).free < FLOOR:
        raise ValueError("free space below 20 GiB")
    if tool_errors(args.tool_bundle, manifest):
        raise ValueError("tool bundle does not match reviewed pins")
    errors = image_errors(args.image, parity.digest(args.manifest))
    if errors:
        raise ValueError("; ".join(errors))
    remove_legacy_ssh()
    account = create_account()
    configure_hold_directories(account)
    hosted.trusted_directory(CONFIG, create=True)
    CONFIG.chmod(0o755)
    if args.data_volume:
        configure_automount()
    args.state_root.mkdir(parents=True, exist_ok=True)
    os.chown(args.state_root, account.pw_uid, account.pw_gid)
    args.state_root.chmod(0o700)
    # Every check that can refuse the new programs runs on copies beside the
    # installed ones. A refused update then leaves the runner working as it was.
    staging = CONFIG / "staging"
    try:
        stage_programs(args, staging)
        host, host_group = hosted.stage(staging, args.motor_host, host_config, run, private_write)
    except BaseException:
        shutil.rmtree(staging, ignore_errors=True)
        raise
    stop_jobs(account)
    for name in PROGRAMS:
        os.replace(staging / name, CONFIG / name)
    tools = args.state_root / "tools"
    if tools.exists():
        shutil.rmtree(tools)
    shutil.copytree(args.tool_bundle, tools, symlinks=False)
    errors = tool_errors(tools, manifest)
    if errors:
        raise ValueError("; ".join(errors))
    for path in [tools, *tools.rglob("*")]:
        os.chown(path, 0, 0)
        path.chmod(0o555 if path.is_dir() or os.access(path, os.X_OK) else 0o444)
    shutil.copyfile(args.manifest, CONFIG / "toolchain.json")
    (CONFIG / "vm.toml").write_text(vm_configuration(args.image, CONFIG / "motor-macvm", tools, manifest,
                                                     args.hold_window, job_vms=job_vms, build_disk_reserve_gib=reserve))
    installed: dict[str, object] = {"runner": str(CONFIG / "motor-runner"), "helper": str(CONFIG / "motor-macvm"),
                 "manifest_sha256": parity.digest(CONFIG / "toolchain.json"),
                 "operator_account": args.operator_account, "data_volume": args.data_volume,
                 "automount_managed": bool(args.data_volume), "job_vms": job_vms}
    installed["hold_window"] = args.hold_window
    if reserve is not None:
        installed["build_disk_reserve_gib"] = reserve
    if args.signing_team:
        installed["signing_team"] = args.signing_team
    for directory in (HOME / "Library", PLIST.parent):
        directory.mkdir(parents=True, exist_ok=True)
        os.chown(directory, account.pw_uid, account.pw_gid)
        directory.chmod(0o755)
    if args.data_volume:
        log_directory().mkdir(parents=True, exist_ok=True)
        os.chown(log_directory(), account.pw_uid, account.pw_gid)
        log_directory().chmod(0o700)
    login_changed = configure_login(account)
    if login_changed:
        print("Restart required: the auto-login user changed to motor. The installer will not restart the host.")
    host_uid, registration = hosted.install(CONFIG, staging, host, host_group, account, host_config, run, private_write)
    private_write(PLIST, plistlib.dumps(agent(CONFIG / "motor-runner", args.state_root, args.instance, CONFIG / "vm.toml",
                                            *current_metrics, data_volume=args.data_volume, tenant_host_uid=host_uid)))
    os.chown(PLIST, 0, 0)
    PLIST.chmod(0o644)
    installed["auto_login_managed"] = True
    installed["tenant_host_uid"] = host_uid
    (CONFIG / "install.json").write_text(json.dumps(installed, indent=2) + "\n")
    if has_gui_session(account):
        run("/bin/launchctl", "bootstrap", gui_domain(account), PLIST)
    else:
        print("motor has no Aqua login session; restart for auto-login to start the LaunchAgent.")
    run("/bin/launchctl", "bootstrap", "system", hosted.PLIST)
    shutil.rmtree(staging)
    print(registration)
    print("Per-job ceiling: 4 vCPU / 6144 MiB")
    print("Installed VM runner. Run --check after launchd creates the socket; no VM qualification is implied.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", nargs="?", choices=("install", "uninstall", "metrics-key", "metrics-config"), default="install")
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--manifest", type=Path, default=HERE / "toolchain.json")
    parser.add_argument("--state-root", type=Path, default=Path("/Users/motor/.motor"))
    parser.add_argument("--image", type=Path)
    parser.add_argument("--data-volume", type=lambda value: str(uuid.UUID(value)).upper(), metavar="UUID",
                        help="pin state and image to this ownership-enabled, fixed-media APFS volume (updates/check use the recorded UUID)")
    parser.add_argument("--operator-account", metavar="NAME",
                        help="invoking operator account; required for first install, recorded for updates")
    parser.add_argument("--signing-team", metavar="TEAM_ID",
                        help="require the runner and helper to be signed by this team and keep that signature (recorded for updates)")
    parser.add_argument("--instance", default="macos")
    parser.add_argument("--job-vms", type=int, choices=(1, 2),
                        help="concurrent macOS job VMs; defaults to 1 on first install, updates preserve the installed value")
    parser.add_argument("--build-disk-reserve-gib", type=int, metavar="GIB",
                        help="host space kept free for one job's build disk, 8 to 128; the runner uses 128 without it, updates preserve the installed value")
    parser.add_argument("--hold-window", help="always or UTC HH:MM-HH:MM; first install defaults to 03:00-05:00, updates preserve the installed window")
    parser.add_argument("--runner", type=Path)
    parser.add_argument("--motor-host", type=Path, help="motor-host binary for macOS arm64")
    parser.add_argument("--account", action="append", help="broker acct: or org: subject (repeat for each allowed subject)")
    parser.add_argument("--endpoint", help="motor-host LAN IPv4:port")
    parser.add_argument("--host-id", help="broker host identity (must match on reinstall)")
    parser.add_argument("--report-reservation", action="store_true",
                        help="tell the broker while a whole-machine hold is requested or granted; "
                             "only once the broker accepts it, and repeat on every reinstall")
    parser.add_argument("--vm-helper", type=Path)
    parser.add_argument("--metrics-endpoint", help="HTTPS origin; requires --metrics-host-id (install preserves existing settings; first install defaults off)")
    parser.add_argument("--metrics-host-id", help="monitor host id: [A-Za-z0-9._-]{1,64}")
    parser.add_argument("--disable-metrics", action="store_true", help="metrics-config: stage metrics removal")
    parser.add_argument("--tool-bundle", type=Path)
    args = parser.parse_args()
    if args.job_vms is not None and (args.check or args.operation != "install"):
        parser.error("--job-vms requires install without --check")
    if args.build_disk_reserve_gib is not None and (args.check or args.operation != "install"):
        parser.error("--build-disk-reserve-gib requires install without --check")
    try:
        metrics_flags(args.metrics_endpoint, args.metrics_host_id)
        if args.disable_metrics and (args.operation != "metrics-config" or args.metrics_endpoint):
            raise ValueError("--disable-metrics is exclusive to metrics-config without a metrics pair")
    except ValueError as error:
        parser.error(str(error))
    if sys.platform != "darwin" or os.geteuid() != 0:
        parser.error("run on the VM host with sudo from the operator account")
    if args.operation in ("metrics-key", "metrics-config"):
        if args.check:
            parser.error("--check requires install")
        if args.operation == "metrics-key":
            installed_metrics_key()
        else:
            if not args.metrics_endpoint and not args.disable_metrics:
                parser.error("metrics-config requires a metrics pair or --disable-metrics")
            stage_metrics(args.metrics_endpoint, args.metrics_host_id)
        return 0
    if args.operation == "uninstall":
        if args.check:
            parser.error("--check and uninstall are exclusive")
        uninstall()
        return 0
    if not args.image or not args.state_root.is_absolute() or not args.image.is_absolute() or not re.fullmatch(r"[A-Za-z0-9_-]+", args.instance):
        parser.error("absolute --image/--state-root and a plain --instance are required")
    manifest_path = CONFIG / "toolchain.json" if args.check else args.manifest
    manifest = json.loads(manifest_path.read_text())
    pinlock.require_ready(manifest)
    parity.validate(manifest, json.loads((HERE.parent / "runner/toolchain.json").read_text()))
    if args.check:
        errors = check_install(args.state_root, args.image, args.instance, manifest,
                               metrics_endpoint=args.metrics_endpoint, metrics_host_id=args.metrics_host_id,
                               data_volume=args.data_volume)
        try:
            metrics = metrics_report(plistlib.loads(PLIST.read_bytes()).get("ProgramArguments", []))
        except ValueError as error:
            metrics = {"error": str(error)}
        print(json.dumps({"passed": not errors, "checks": 12, "errors": errors, "metrics": metrics}, indent=2))
        return int(bool(errors))
    for name in ("runner", "vm_helper", "tool_bundle"):
        if getattr(args, name) is None:
            parser.error("install requires --" + name.replace("_", "-"))
    try:
        install(args, manifest)
    except ValueError as error:
        parser.error(str(error))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print("macOS runner refused: " + str(error), file=sys.stderr)
        sys.exit(1)
