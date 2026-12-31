#!/usr/bin/python3
"""Runs inside the disposable chroot, using only its staged inputs and public downloads."""

import hashlib
import errno
import importlib.util
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import stat
import subprocess
import urllib.request

from debian_mirror import mirror_url

BUILD = Path("/srv/build")
PREFIX = Path("/usr/local/lib/motor")
GUEST_SERVICES = ("motor-tenant-agent.service", "motor-net-rules.service", "motor-image-check.service")
MODULE_LOAD_DIRS = ("etc/modules-load.d", "run/modules-load.d", "usr/local/lib/modules-load.d",
                    "usr/lib/modules-load.d", "lib/modules-load.d")
AGENT_VALIDATED_PATHS = (Path("/tenant"), Path("/Users"), Path("/home"), PREFIX / "cargo/bin")
# Image tools shared by every tenant's jobs. They never change per tenant, so
# they ship root-owned and readable by every account. The tenant runner then
# finds them readable and skips its startup ACL grant, which on the VM's RAM
# overlay would copy the whole toolchain up into memory on every boot.
TOOL_TREES = (PREFIX / "rustup", PREFIX / "cargo", PREFIX / "bun", PREFIX / "android-sdk", Path("/usr/local/go"))
# The tenant agent binds the tenant's own directories over these before the
# runner starts, so anything the image put beneath them would vanish at boot.
TENANT_WORKSPACE_ROOTS = (Path("/home"), Path("/Users"))
JAVASCRIPT_SETUP_PASS = "PASS runner JavaScript setup: bun.lock, package-lock.json and pnpm-lock.yaml installs"


def load_root_paths():
    # The chroot stages guest/ beside this script, as the source tree does.
    spec = importlib.util.spec_from_file_location("root_paths", Path(__file__).resolve().parent / "guest/root_paths.py")
    if spec is None or spec.loader is None:
        raise ImportError("cannot load the root-owned path check")
    loaded = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(loaded)
    return loaded


root_paths = load_root_paths()


def run(*args, capture=False) -> str:
    result = subprocess.run(args, check=True, text=True, stdout=subprocess.PIPE if capture else None)
    return result.stdout.strip() if capture else ""


def refuse_probe(args, expected):
    result = subprocess.run(["motor-runner", *args], text=True, capture_output=True)
    if result.returncode == 0 or expected not in result.stderr:
        raise ValueError(f"runner capability probe failed: {args}: {result.stderr}")


def extract(archive, destination, *options):
    # Release archives record their creator's owner (Node's stores uid 1001)
    # and modes, and tar run as root restores both. Extract as root-owned files
    # instead, with modes masked by a fixed 022 umask, so no other account can
    # write where root later executes from.
    previous = os.umask(0o022)
    try:
        run("tar", "--no-same-owner", "--no-same-permissions", *options, "-xf", str(archive),
            "-C", str(destination))
    finally:
        os.umask(previous)


def download(url, destination, expected):
    if not re.fullmatch(r"[0-9a-f]{64}", expected):
        raise ValueError(f"invalid published SHA-256 for {url}")
    urllib.request.urlretrieve(url, destination)
    actual = hashlib.sha256(destination.read_bytes()).hexdigest()
    if actual != expected:
        raise ValueError(f"download SHA-256 mismatch: {url}")


def published_hash(url, filename):
    text = urllib.request.urlopen(url).read().decode()
    for line in text.splitlines():
        fields = line.split()
        if len(fields) == 2 and fields[1].lstrip("*") == filename:
            return fields[0]
    raise ValueError(f"no checksum for {filename} at {url}")


def configure_apt(pins, mirror):
    # The cache only supplies bytes: apt still verifies signed Release metadata
    # and its Packages/package hashes. Only snapshot expiry checks are disabled.
    Path("/etc/apt/sources.list").write_text(
        f"deb {mirror} {pins['debian_suite']} main\n")
    Path("/etc/apt/apt.conf.d/99snapshot").write_text(
        'Acquire::Check-Valid-Until "false";\nAcquire::Retries "3";\n'
        'APT::Update::Error-Mode "any";\nAcquire::AllowInsecureRepositories "false";\n'
        'APT::Get::AllowUnauthenticated "false";\n')


def install_job_packages(pins, manifest):
    """Installs the shared job package contract with apt inside the guest.

    debootstrap installs only the base system: its resolver can't satisfy a
    dependency that only a virtual package provides, and the GTK and WebKit
    development packages jobs need depend on several. apt resolves those. Both
    read the same pinned Debian snapshot, so a package gets the version
    debootstrap would have picked; recommends stay out, as with debootstrap.
    """
    configure_apt(pins, mirror_url(pins))
    # Tenant jobs build the static runner too; their role includes musl-tools
    # so apt supplies musl-gcc and its matching libc development files.
    packages = sorted(set(manifest["apt_packages"]["required"] + manifest["apt_packages"]["by_role"]["tenant"]))
    os.environ["DEBIAN_FRONTEND"] = "noninteractive"
    run("apt-get", "update")
    run("apt-get", "install", "-y", "--no-install-recommends", *packages)


def install_tools(pins):
    # Use the same measured releases, target/component sets and installers as
    # Boat; tenant-only pins describe the OS and kernel, never a second toolchain.
    spec = importlib.util.spec_from_file_location("boat_tools", BUILD / "script/boat-image/install.py")
    if spec is None or spec.loader is None:
        raise ImportError("cannot load the shared image tool installer")
    shared = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(shared)
    manifest = json.loads((BUILD / "script/runner/toolchain.json").read_text())
    shared.parity.validate(manifest)
    run("apt-get", "purge", "-y", "binaryen")
    shared.tools(manifest, role="tenant")
    # Not part of the shared installer: only this image may contain Google's
    # packages (accepted_os_differences in toolchain.json).
    run("/usr/bin/python3", str(BUILD / "script/runner/android-sdk.py"), "--install")

    # The shared installer has already put Bun under PREFIX (toolchain.json's
    # tenant path), outside /home.
    PREFIX.mkdir(parents=True, exist_ok=True)
    (PREFIX / "cargo").mkdir()
    shutil.copytree(BUILD / "cargo-home/bin", PREFIX / "cargo/bin", symlinks=True)
    shutil.move("/home/ubuntu/.rustup", PREFIX / "rustup")
    retire_tool_home()
    # Root runs these files, so they get a fixed root-only-writable mode rather
    # than whatever mode the build checkout's umask left on the source copy.
    def install_file(source, destination):
        shutil.copyfile(source, destination)
        os.chmod(destination, 0o644)

    for name in ("sccache-inputs.sha256", "sccache-artifacts.json"):
        install_file(BUILD / name, PREFIX / name)
    parity_dir = PREFIX / "parity"
    parity_dir.mkdir(mode=0o755)
    for name in shared.parity.PARITY_FILES:
        install_file(BUILD / "script/runner" / name, parity_dir / name)
    # Only immutable binaries and toolchains enter the image, not install caches.
    os.environ.update(CARGO_HOME=str(PREFIX / "cargo"), RUSTUP_HOME=str(PREFIX / "rustup"),
                      PATH=f"{PREFIX}/bun/bin:{PREFIX}/cargo/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")


def retire_tool_home(home=Path("/home/ubuntu")):
    """The shared installer builds the Rust toolchain under /home/ubuntu, as on
    Boat. In a tenant VM /home is the tenant's own directory, bound over the
    image's, so nothing may stay there; refuse, naming it, if anything did."""
    left = sorted(str(path) for path in home.iterdir())
    if left:
        raise ValueError(f"image tools left under {home}, which a tenant's /home hides at boot: {left}")
    home.rmdir()


def verify_workspace_roots_empty(roots=TENANT_WORKSPACE_ROOTS):
    for root in roots:
        left = sorted(str(path) for path in root.iterdir())
        if left:
            raise ValueError(f"image files under {root}, which the tenant agent binds over at attach: {left}")
    return [str(root) for root in roots]


def verify_javascript_setup(scratch=BUILD / "javascript-setup-check", runner="motor-runner"):
    """Run the tenant runner's own trusted JavaScript dependency setup, with
    the tool locations its --tenant-vm role uses, on bun.lock,
    package-lock.json and pnpm-lock.yaml fixtures, so a setup tool missing from
    where the runner looks fails the image build rather than every job."""
    output = run(runner, "check-javascript-setup", "--tenant-vm", "--scratch", str(scratch), capture=True)
    shutil.rmtree(scratch)
    if output.splitlines()[-1:] != [JAVASCRIPT_SETUP_PASS]:
        raise ValueError(f"runner JavaScript setup check did not pass: {output}")
    return output.splitlines()


def install_services(source, destination):
    destination.mkdir(parents=True, exist_ok=True)
    for name in GUEST_SERVICES:
        shutil.copy2(source / name, destination / name)


def clear_module_load_requests(root):
    # Required drivers are built in. Even an empty vendor .conf can start the
    # loader via ConditionDirectoryNotEmpty, despite the missing module store.
    for relative in MODULE_LOAD_DIRS:
        directory = root / relative
        if directory.exists():
            for path in directory.iterdir():
                if path.is_dir() and not path.is_symlink():
                    raise ValueError(f"unexpected directory in module-load configuration: {path}")
                path.unlink()
    legacy = root / "etc/modules"
    legacy.parent.mkdir(parents=True, exist_ok=True)
    legacy.unlink(missing_ok=True)
    legacy.write_text("")
    dropin = root / "etc/systemd/system/systemd-modules-load.service.d/10-motor-console.conf"
    dropin.parent.mkdir(parents=True, exist_ok=True)
    dropin.write_text("[Service]\nStandardOutput=journal+console\nStandardError=journal+console\n")


def verify_no_module_load_requests(root):
    entries = []
    for relative in MODULE_LOAD_DIRS:
        directory = root / relative
        if directory.exists():
            entries.extend(str(path) for path in directory.iterdir())
    legacy = root / "etc/modules"
    if legacy.exists() and legacy.read_text().strip():
        entries.append(str(legacy))
    if entries:
        raise ValueError(f"image must not request loadable kernel modules: {entries}")
    return []


def agent_path_components(root):
    paths = {root}
    for path in AGENT_VALIDATED_PATHS:
        current = root
        for part in path.parts[1:]:
            current = current / part
            paths.add(current)
    return sorted(paths, key=lambda path: (len(path.parts), str(path)))


def normalize_agent_paths(root, own=os.chown):
    for path in agent_path_components(root):
        metadata = path.lstat()
        if not stat.S_ISDIR(metadata.st_mode):
            raise ValueError(f"image agent path is not a real directory: {path}")
        own(path, 0, 0)
        path.chmod(0o755)


def verify_agent_paths(root, owner=0):
    # AGENT_VALIDATED_PATHS drives both normalization and this component walk.
    # Like the guest agent, require real directories, the expected uid, and no
    # group/other write permission on the final path and every ancestor.
    for path in agent_path_components(root):
        metadata = path.lstat()
        if not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != owner or metadata.st_mode & 0o022:
            raise ValueError(f"unsafe image agent directory {path}: uid={metadata.st_uid} mode={metadata.st_mode & 0o7777:04o}; expected uid={owner}, real directory, no group/other write")
    return [str(path) for path in AGENT_VALIDATED_PATHS]


tool_tree_entries = root_paths.tree_entries


def publish_tool_trees(roots=TOOL_TREES, own=os.lchown):
    for root in roots:
        for path in tool_tree_entries(root):
            metadata = path.lstat()
            own(path, 0, 0)
            if stat.S_ISLNK(metadata.st_mode):
                continue
            mode = stat.S_IMODE(metadata.st_mode) & ~0o022
            searchable = stat.S_ISDIR(metadata.st_mode) or mode & 0o111
            path.chmod(mode | (0o555 if searchable else 0o444))


def has_access_acl(path):
    try:
        os.getxattr(path, "system.posix_acl_access", follow_symlinks=False)
    except OSError as error:
        if error.errno in (errno.ENODATA, errno.EOPNOTSUPP):
            return False
        raise
    return True


def verify_tool_trees(roots=TOOL_TREES, acl=has_access_acl, owner=0, group=0):
    # Mirrors the runner's startup check: root owner and group, no extended
    # ACL, group and other may read every file and search every directory.
    counts = {}
    for root in roots:
        count = 0
        for path in tool_tree_entries(root):
            metadata = path.lstat()
            if metadata.st_uid != owner or metadata.st_gid != group:
                raise ValueError(f"image tool path is not root-owned: {path}: {metadata.st_uid}:{metadata.st_gid}")
            if stat.S_ISLNK(metadata.st_mode):
                continue
            mode = stat.S_IMODE(metadata.st_mode)
            needed = 0o055 if stat.S_ISDIR(metadata.st_mode) else 0o044
            if mode & needed != needed or mode & 0o022 or acl(path):
                raise ValueError(f"image tool path is not plainly world-readable: {path}: mode {mode:04o}")
            count += 1
        counts[str(root)] = count
    return counts


def install_journal_retention():
    run("install", "-D", "-o", "root", "-g", "root", "-m", "0644",
        str(BUILD / "script/runner/journald/60-motor-retention.conf"),
        "/etc/systemd/journald.conf.d/60-motor-retention.conf")


def configure(pins):
    spec = importlib.util.spec_from_file_location("job_account", BUILD / "script/runner/job-account.py")
    if spec is None or spec.loader is None:
        raise ImportError("cannot load the shared job identity installer")
    job_account = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(job_account)
    job_account.ensure(json.loads((BUILD / "script/runner/toolchain.json").read_text())['job_identity_by_role']['tenant'], run)
    for account in ("motor-cache",):
        run("useradd", "--system", "--user-group", "--home-dir", "/nonexistent",
            "--shell", "/usr/sbin/nologin", account)
    job_account.ensure_setup(run)
    for directory in ("tenant", "Users", "home", "overlay", ".lower", "usr/local/libexec", "etc/nftables.d"):
        Path("/", directory).mkdir(parents=True, exist_ok=True)
    normalize_agent_paths(Path("/"))
    publish_tool_trees()
    shutil.copy2(BUILD / "motor-runner", "/usr/local/bin/motor-runner")
    Path("/usr/local/bin/motor-runner").chmod(0o755)
    shutil.copy2(BUILD / "guest/motor-init", "/sbin/motor-init")
    Path("/sbin/motor-init").chmod(0o755)
    shutil.copy2(BUILD / "guest/hosted_image_check.py", "/usr/local/libexec/hosted_image_check.py")
    Path("/usr/local/libexec/hosted_image_check.py").chmod(0o755)
    install_services(BUILD / "guest", Path("/etc/systemd/system"))
    run("install", "-o", "root", "-g", "root", "-m", "0644",
        str(BUILD / "script/runner/motor_network_ready.py"), "/usr/local/libexec/motor_network_ready.py")
    run("install", "-o", "root", "-g", "root", "-m", "0644",
        str(BUILD / "script/runner/units/system/motor-jobs.slice"),
        "/etc/systemd/system/motor-jobs.slice")
    clear_module_load_requests(Path("/"))
    rules = (BUILD / "script/runner/motor-net.nft").read_text()
    if rules.count("enp6s0") != 3:
        raise ValueError("unexpected runner network interface template")
    Path("/etc/nftables.d/motor-net.nft").write_text(rules.replace("enp6s0", "eth0"))
    Path("/etc/sysctl.d/90-motor.conf").write_text("net.ipv4.ip_forward=1\nkernel.modules_disabled=1\n")
    shutil.copy2(BUILD / "script/runner/sysctl/60-motor-inotify.conf", "/etc/sysctl.d/60-motor-inotify.conf")
    install_journal_retention()
    Path("/etc/hostname").write_text("motor-tenant\n")
    Path("/etc/hosts").write_text("127.0.0.1 localhost\n127.0.1.1 motor-tenant\n")
    Path("/etc/resolv.conf").unlink(missing_ok=True)
    Path("/etc/resolv.conf").write_text("")
    Path("/etc/machine-id").write_text("")
    dbus_id = Path("/var/lib/dbus/machine-id")
    dbus_id.unlink(missing_ok=True)
    Path("/etc/fstab").write_text("tmpfs /tmp tmpfs mode=1777,nodev,nosuid 0 0\n")
    Path("/etc/default/locale").write_text("LANG=C.UTF-8\n")
    Path("/etc/profile.d/motor-tools.sh").write_text(
        f"export RUSTUP_HOME={PREFIX}/rustup\nexport PATH={PREFIX}/cargo/bin:$PATH\n")
    # The shipped image names the public snapshot, never a build host's local
    # cache, so an image's content doesn't depend on where it was built.
    configure_apt(pins, f"https://snapshot.debian.org/archive/debian/{pins['debian_snapshot']}/")
    run("systemctl", "enable", "motor-tenant-agent.service")
    run("systemctl", "mask", "systemd-networkd.service", "systemd-resolved.service",
        "systemd-remount-fs.service",
        "apt-daily.timer", "apt-daily-upgrade.timer", "unattended-upgrades.service",
        "ufw.service", "nftables.service", "nats-server.service", "ssh.service", "ssh.socket",
        "serial-getty@ttyS0.service")
    for key in Path("/etc/ssh").glob("ssh_host_*"):
        key.unlink()
    run("systemctl", "set-default", "multi-user.target")


def verify_git(manifest, unit=BUILD / "guest/motor-tenant-agent.service", which=shutil.which):
    """The git that the guest runner and its jobs find first on the agent
    unit's PATH is the build server's release, not Debian's older package."""
    spec = manifest["tools"]["git"]
    search = next(line.removeprefix("Environment=PATH=") for line in Path(unit).read_text().splitlines()
                  if line.startswith("Environment=PATH="))
    path = which("git", path=search)
    if path != spec["path_by_role"]["tenant"]:
        raise ValueError(f"git resolves to {path}, not the pinned build")
    actual = run(path, "--version", capture=True)
    if actual != spec["version"]:
        raise ValueError(f"git version differs: {actual}")
    return actual


def verify_wasm_opt(manifest, unit=BUILD / "guest/motor-tenant-agent.service", which=shutil.which):
    spec = manifest["tools"]["wasm-opt"]
    search = next(line.removeprefix("Environment=PATH=") for line in Path(unit).read_text().splitlines()
                  if line.startswith("Environment=PATH="))
    path = which("wasm-opt", path=search)
    if path != spec["path_by_role"]["tenant"]:
        raise ValueError(f"wasm-opt resolves to {path}, not the pinned Binaryen release")
    actual = run(path, "--version", capture=True)
    expected_major = re.fullmatch(r"wasm-opt version (\d+)", spec["version"])
    actual_major = re.match(r"wasm-opt version (\d+)(?:\s|$)", actual)
    if not expected_major or not actual_major or expected_major.group(1) != actual_major.group(1):
        raise ValueError(f"wasm-opt major version differs: {actual}")
    return actual


def load_android_sdk():
    spec = importlib.util.spec_from_file_location("android_sdk", BUILD / "script/runner/android-sdk.py")
    if spec is None or spec.loader is None:
        raise ImportError("cannot load the Android SDK checks")
    loaded = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(loaded)
    return loaded


def job_view_script(root, paths, identity, environment, command):
    """A shell script that runs `command` as the job account in an empty root
    holding only `paths`, read-only, plus /proc, /dev and private scratch."""
    lines = ["set -eu", shlex.join(["mkdir", "-p", f"{root}/proc", f"{root}/dev", f"{root}/tmp",
                                    f"{root}/motor-home/tmp"])]
    for path in map(Path, paths):
        target = f"{root}{path}"
        if path.is_dir():
            lines.append(shlex.join(["mkdir", "-p", target]))
        elif path.exists():
            lines += [shlex.join(["mkdir", "-p", str(Path(target).parent)]), shlex.join(["touch", target])]
        else:
            continue
        lines += [shlex.join(["mount", "--bind", str(path), target]),
                  shlex.join(["mount", "-o", "remount,bind,ro", target])]
    owner = f"{identity['uid']}:{identity['gid']}"
    lines += [shlex.join(["mount", "--bind", "/proc", f"{root}/proc"]),
              shlex.join(["mount", "--rbind", "/dev", f"{root}/dev"]),
              shlex.join(["chmod", "1777", f"{root}/tmp"]),
              shlex.join(["chown", "-R", owner, f"{root}/motor-home"]),
              "exec " + shlex.join(["chroot", f"--userspec={owner}", "--groups=", str(root), "/usr/bin/env", "-i",
                                    *(f"{name}={value}" for name, value in environment.items()), *command])]
    return "\n".join(lines) + "\n"


def verify_job_tool(manifest, scratch, mountinfo, label, command):
    """Exercise tools as the job account with only the system paths jobs see."""
    environment = {**manifest["job_environment"], **manifest["job_environment_by_role"]["tenant"]}
    environment = {name: value for name, value in environment.items() if value is not None}
    environment["HOME"] = "/motor-home"
    scratch.mkdir()
    script = job_view_script(scratch, load_android_sdk().JOB_SYSTEM_PATHS,
                             manifest["job_identity_by_role"]["tenant"], environment, command)
    # The mounts live in this command's own mount namespace and end with it.
    # build-rootfs.sh's namespace is private already, and a chroot's root is no
    # mount point, so unshare must not try to change its propagation.
    # A failed probe prints its JSON report, so take the output before raising.
    result = subprocess.run(["unshare", "--mount", "--propagation", "unchanged", "--", "/bin/sh", "-c", script],
                            text=True, stdout=subprocess.PIPE)
    if result.returncode != 0:
        raise ValueError(f"{label} tools fail with a job's view of the image: {result.stdout.strip()}")
    if any(line.split()[4].startswith(str(scratch)) for line in mountinfo.read_text().splitlines()):
        raise ValueError(f"job view mounts remain below {scratch}")
    shutil.rmtree(scratch)
    return json.loads(result.stdout)


def verify_android(manifest, scratch=BUILD / "job-view-check", mountinfo=Path("/proc/self/mountinfo")):
    return verify_job_tool(manifest, scratch, mountinfo, "Android",
                           ["/usr/bin/python3", str(PREFIX / "parity/android-sdk.py"), "--probe", "--job"])


def verify_go(manifest, scratch=BUILD / "go-job-view-check", mountinfo=Path("/proc/self/mountinfo")):
    return verify_job_tool(manifest, scratch, mountinfo, "Go",
                           ["/usr/bin/python3", str(PREFIX / "parity/go-toolchain.py"), "--probe"])


def verify(pins):
    systemd = run("/usr/lib/systemd/systemd", "--version", capture=True)
    if int(systemd.split()[1]) < 257:
        raise ValueError("runner isolation requires systemd >=257 (PrivatePIDs)")
    inventory = {"systemd": systemd, "rust_toolchains": {}}
    inventory["agent_validated_paths"] = verify_agent_paths(Path("/"))
    inventory["static_module_load_requests"] = verify_no_module_load_requests(Path("/"))
    parity = json.loads(run("python3", str(PREFIX / "parity/toolchain-parity.py"),
                            "--check", "--role", "tenant", capture=True))
    inventory["parity"] = parity
    inventory["rust_toolchains"] = parity["observed"]["rust_toolchains"]
    inventory["runner"] = run("motor-runner", "--version", capture=True)
    manifest = json.loads((BUILD / "script/runner/toolchain.json").read_text())
    inventory["git"] = verify_git(manifest)
    inventory["wasm_opt"] = verify_wasm_opt(manifest)
    inventory["android"] = verify_android(manifest)
    inventory["go"] = verify_go(manifest)
    inventory["empty_workspace_roots"] = verify_workspace_roots_empty()
    inventory["javascript_setup"] = verify_javascript_setup()
    # Both errors occur during parsing, before a listener or runner can be opened.
    refuse_probe(["tenant-agent", "image-capability-probe"], "tenant-agent takes no arguments")
    # The runner's test job_image_probe_gets_the_refusal_the_recipe_expects runs
    # this same question, because nothing else notices a change before an image build.
    refuse_probe(["image-capability-probe", "--tenant-vm", "--backend", "macos-vm"],
                 "--tenant-vm requires the Linux host backend")
    inventory["sccache"] = run("sccache", "--version", capture=True)
    expected_sccache = f"sccache {manifest['sccache']['version']}"
    if inventory["sccache"] != expected_sccache:
        raise ValueError(f"expected {expected_sccache}, found {inventory['sccache']}")
    inventory["sccache_sha256"] = hashlib.sha256((PREFIX / "cargo/bin/sccache").read_bytes()).hexdigest()
    inventory["python"] = run("python3", "--version", capture=True)
    run("python3", "-c", "from PIL import Image, ImageChops", capture=True)
    run("pkg-config", "--exists", "alsa", capture=True)
    run("test", "-f", "/usr/include/alsa/asoundlib.h", capture=True)
    run("zip", "-v", capture=True)
    run("gnome-keyring-daemon", "--version", capture=True)
    inventory["nextest"] = run("cargo", "nextest", "--version", capture=True)
    run("systemd-analyze", "verify", "/etc/systemd/system/motor-tenant-agent.service",
        "/etc/systemd/system/motor-net-rules.service", "/etc/systemd/system/motor-image-check.service",
        "/etc/systemd/system/motor-jobs.slice")
    # Last, after every tool above has run and could have added files.
    inventory["world_readable_tool_trees"] = verify_tool_trees()
    inventory["root_owned_paths"] = root_paths.require(root_paths.TENANT_ROOTS)
    (BUILD / "tools.json").write_text(json.dumps(inventory, indent=2, sort_keys=True) + "\n")
    (BUILD / "packages.txt").write_text(run("dpkg-query", "-W", "-f=${Package}\t${Version}\n", capture=True) + "\n")
    print(f"guest inventory: {len(pins['packages'])} base packages; {len(inventory['rust_toolchains'])} Rust toolchains; "
          "4 JS tools; runner tenant-agent and JavaScript setup, git, sccache, nextest and Python executed")


def main():
    pins = json.loads((BUILD / "versions.json").read_text())
    install_job_packages(pins, json.loads((BUILD / "script/runner/toolchain.json").read_text()))
    install_tools(pins)
    configure(pins)
    verify(pins)
    run("apt-get", "clean")
    shutil.rmtree("/var/lib/apt/lists")
    for cache in ("/root/.npm", "/root/.cache", "/root/.android", "/tmp/hsperfdata_root"):
        if Path(cache).exists():
            shutil.rmtree(cache)
    # Do not seed every fresh guest from the same saved systemd random-seed file.
    Path("/var/lib/systemd/random-seed").unlink(missing_ok=True)


if __name__ == "__main__":
    main()
