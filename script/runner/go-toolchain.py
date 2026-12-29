#!/usr/bin/env python3
"""Install or exercise the pinned Go toolchain in Linux job images."""

import argparse
import errno
import hashlib
from itertools import chain
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import subprocess
import tarfile
import tempfile
import urllib.request

ROOT = Path("/usr/local/go")
BIN = Path("/usr/local/bin")
NAMES = ("go", "gofmt")
ROLES = ["boat", "tenant"]
MANIFEST = Path(__file__).with_name("toolchain.json")


def validate(manifest):
    tools = manifest["tools"]
    go = tools.get("go", {})
    version = go.get("version", "")
    release = re.fullmatch(r"go version (go\d+\.\d+\.\d+) linux/amd64", version)
    archive = go.get("source", {})
    # The generic runtime archive installer does not install Go's two aliases.
    if ("archive" in go or not release
            or archive.get("url") != f"https://go.dev/dl/{release[1]}.linux-amd64.tar.gz"
            or not re.fullmatch(r"[a-f0-9]{64}", archive.get("sha256", ""))
            or archive.get("install_dir") != str(ROOT)):
        raise ValueError("invalid pinned Go archive or install directory")
    for name in NAMES:
        spec = tools.get(name, {})
        if (spec.get("path") != str(BIN / name) or spec.get("realpath") != str(ROOT / "bin" / name)
                or spec.get("roles") != ROLES or spec.get("version") != version
                or any(key in spec for key in ("path_by_role", "job_path"))
                or spec.get("version_from") != ("go" if name == "gofmt" else None)):
            raise ValueError(f"invalid pinned Go executable layout: {name}")
    return archive


def tree_entries(root):
    def fail(error):
        raise error

    yield root
    for parent, directories, files in os.walk(root, onerror=fail):
        for name in directories + files:
            yield Path(parent, name)


def safe_installed_mode(path, metadata):
    mode = stat.S_IMODE(metadata.st_mode)
    if (metadata.st_uid != 0 or metadata.st_gid != 0
            or (not stat.S_ISLNK(metadata.st_mode) and mode & 0o7022)):
        raise ValueError(f"unsafe ownership or permissions on installed Go path: {path}")
    # ACLs can grant write access that the mode bits alone do not describe.
    unsafe_attributes = {"system.posix_acl_access", "system.posix_acl_default", "security.capability"}
    try:
        attributes = os.listxattr(path, follow_symlinks=False)
    except OSError as error:
        if error.errno != errno.EOPNOTSUPP:
            raise
        attributes = ()
    if unsafe_attributes.intersection(attributes):
        raise ValueError(f"unsafe access attributes on installed Go path: {path}")
    return mode


def compare_tree(staged, installed):
    expected, actual = staged.lstat(), installed.lstat()
    mode = safe_installed_mode(installed, actual)
    kind = stat.S_IFMT(expected.st_mode)
    if stat.S_IFMT(actual.st_mode) != kind or mode != stat.S_IMODE(expected.st_mode):
        raise ValueError(f"installed Go path differs in type or mode: {installed}")
    if kind == stat.S_IFDIR:
        names = {path.name for path in staged.iterdir()}
        if names != {path.name for path in installed.iterdir()}:
            raise ValueError(f"installed Go directory has different entries: {installed}")
        for name in sorted(names):
            compare_tree(staged / name, installed / name)
    elif kind == stat.S_IFLNK:
        if os.readlink(staged) != os.readlink(installed):
            raise ValueError(f"installed Go symlink target differs: {installed}")
    elif kind == stat.S_IFREG:
        if expected.st_size != actual.st_size or expected.st_nlink != actual.st_nlink:
            raise ValueError(f"installed Go file differs in size or link count: {installed}")
        with staged.open("rb") as reference, installed.open("rb") as candidate:
            for block in iter(lambda: reference.read(1024 * 1024), b""):
                if candidate.read(len(block)) != block:
                    raise ValueError(f"installed Go file contents differ: {installed}")
    else:
        raise ValueError(f"unsupported path type in the Go archive: {staged}")


def verify_install_parents(destination, bin_dir):
    # Check the directories that lead to the tree and aliases before trusting
    # any path under them. Do not follow a substituted directory symlink.
    for directory in (destination.parent.parent, destination.parent, bin_dir):
        info = directory.lstat()
        if not stat.S_ISDIR(info.st_mode):
            raise ValueError(f"installed Go path parent is not a real directory: {directory}")
        safe_installed_mode(directory, info)


def verify_existing(staged, destination, bin_dir):
    for name in NAMES:
        alias = bin_dir / name
        info = alias.lstat()
        safe_installed_mode(alias, info)
        if not stat.S_ISLNK(info.st_mode) or os.readlink(alias) != str(ROOT / "bin" / name):
            raise ValueError(f"installed Go alias differs: {alias}")
    compare_tree(staged, destination)


def install(manifest, image=Path("/"), *, reuse_verified=False):
    if os.geteuid() != 0:
        raise PermissionError("Go image installation must run as root")
    archive = validate(manifest)
    destination = image / ROOT.relative_to("/")
    bin_dir = image / BIN.relative_to("/")
    existing = [path for path in (destination, *(bin_dir / name for name in NAMES))
                if os.path.lexists(path)]
    if existing and not reuse_verified:
        raise FileExistsError(f"refusing to overlay an existing Go path: {existing[0]}")
    verify_install_parents(destination, bin_dir)
    with tempfile.TemporaryDirectory(prefix=".motor-go-", dir=destination.parent) as temporary:
        work = Path(temporary)
        download = work / "go.tar.gz"
        sha256 = hashlib.sha256()
        with urllib.request.urlopen(archive["url"], timeout=60) as response, download.open("wb") as stream:
            for block in iter(lambda: response.read(1024 * 1024), b""):
                sha256.update(block)
                stream.write(block)
        if sha256.hexdigest() != archive["sha256"]:
            raise ValueError("Go archive SHA-256 mismatch")
        stage = work / "stage"
        stage.mkdir()
        with tarfile.open(download, "r:gz") as bundle:
            members = bundle.getmembers()
            for entry in members:
                parts = PurePosixPath(entry.name).parts
                if not parts or parts[0] != "go" or ".." in parts:
                    raise ValueError("Go archive contains a path outside go/")
            # The data filter discards archive ownership, masks unsafe modes and
            # prevents links escaping the private staging directory.
            old_umask = os.umask(0o022)
            try:
                bundle.extractall(stage, members, filter="data")
            finally:
                os.umask(old_umask)
        staged = stage / "go"
        if not staged.is_dir() or staged.is_symlink():
            raise ValueError("Go archive does not contain a real go/ directory")
        for path in tree_entries(staged):
            if path.is_symlink() and not path.resolve(strict=True).is_relative_to(staged.resolve()):
                raise ValueError(f"Go archive contains a symlink outside go/: {path}")
        for name in NAMES:
            path = staged / "bin" / name
            if (path.resolve() != staged.resolve() / "bin" / name
                    or not path.is_file() or not os.access(path, os.X_OK)):
                raise ValueError(f"Go archive lacks an executable bin/{name}")
        if existing:
            verify_existing(staged, destination, bin_dir)
            return
        staged.rename(destination)
    for name in NAMES:
        (bin_dir / name).symlink_to(ROOT / "bin" / name)


def offline_environment(search_path):
    # Do not let a caller's workspace, go env file or toolchain selection
    # trigger downloads or change the compiler used by the image check.
    return {"PATH": search_path, "GOTOOLCHAIN": "local", "GOENV": "off", "GOWORK": "off",
            "GOPROXY": "off", "GOSUMDB": "off", "GOVCS": "*:off", "CGO_ENABLED": "0"}


def job_environment(role):
    actual = os.environ
    if actual.get("GOTOOLCHAIN") != "local":
        raise ValueError(f"job GOTOOLCHAIN must be 'local', got {actual.get('GOTOOLCHAIN')!r}")
    cwd = Path.cwd()
    checkout = next((path for path in (cwd, *cwd.parents) if (path / ".git").exists()), None)
    if checkout is None:
        raise ValueError("Go job probe must run from inside its checkout")
    caller_workspace = actual.get("MOTOR_CALLER_WORKSPACE")
    if caller_workspace:
        # A fixed /w checkout runs at a different bind path than the caller
        # path backend.rs uses in the environment. Both must see the same target.
        caller = Path(caller_workspace)
        if (not caller.is_absolute() or not caller.samefile(checkout)
                or not (caller / "target").samefile(checkout / "target")):
            raise ValueError("MOTOR_CALLER_WORKSPACE is not an alias of the Go job checkout and target")
        checkout = caller

    target = checkout / "target"
    if not target.is_dir():
        raise ValueError(f"Go job is missing the checkout target directory: {target}")
    go = target / ".go"
    expected = {"GOPATH": str(go), "GOCACHE": str(go / "build"), "GOMODCACHE": str(go / "pkg/mod")}
    affinity = len(os.sched_getaffinity(0))
    concurrency = os.sysconf("SC_NPROCESSORS_ONLN") if role == "boat" else affinity
    if concurrency < 1 or (role == "boat" and affinity != concurrency):
        raise ValueError(f"Go job expected {concurrency} CPUs, affinity has {affinity}")
    expected["GOMAXPROCS"] = str(concurrency)
    for name, value in expected.items():
        if actual.get(name) != value:
            raise ValueError(f"job {name}: expected {value!r}, got {actual.get(name)!r}")

    # Check the cache directories without filling in missing or incorrect settings.
    # The standard-library fixture does not necessarily write to the module cache.
    for path in (target, go, go / "build", go / "pkg", go / "pkg/mod"):
        if path.is_symlink() or (path.exists() and not path.is_dir()):
            raise ValueError(f"Go job cache path is not a real directory: {path}")
        if path.exists() and not os.access(path, os.W_OK | os.X_OK, effective_ids=True):
            raise PermissionError(f"Go job cache directory is not writable and searchable: {path}")
    return {name: actual[name] for name in (*expected, "GOTOOLCHAIN")}


def verify_job_tool_tree():
    for path in chain((ROOT.parent, BIN), tree_entries(ROOT)):
        kind = path.lstat().st_mode
        if stat.S_ISLNK(kind):
            if not path.is_relative_to(ROOT) or not path.resolve(strict=True).is_relative_to(ROOT):
                raise ValueError(f"Go tool tree symlink points outside the installed tree: {path}")
            # The target is checked at its real path rather than as an alias.
            continue
        if stat.S_ISDIR(kind):
            needed = os.R_OK | os.X_OK
        elif stat.S_ISREG(kind):
            needed = os.R_OK
        else:
            raise ValueError(f"unexpected path type in the Go tool tree: {path}")
        if not os.access(path, needed, effective_ids=True):
            raise PermissionError(f"Go tool tree is not readable/searchable by the job: {path}")
        if os.access(path, os.W_OK, effective_ids=True):
            raise PermissionError(f"Go tool tree is writable by the job: {path}")


def probe(manifest, *, job=False, role=None):
    """Compile and test only this built-in fixture, as a job user, without network."""
    try:
        if os.geteuid() == 0:
            raise PermissionError("Go build probe must run as an unprivileged job user")
        validate(manifest)
        tools = manifest["tools"]
        search_path = os.environ.get("PATH", os.defpath)
        for name in NAMES:
            path = shutil.which(name, path=search_path)
            if path is None or path != tools[name]["path"] or str(Path(path).resolve()) != tools[name]["realpath"]:
                raise ValueError(f"{name} does not resolve to the pinned Go tool on the job PATH")

        caches = job_environment(role) if job else None
        if caches is not None:
            verify_job_tool_tree()
        with tempfile.TemporaryDirectory(prefix="go-image-check-", dir=os.environ.get("TMPDIR")) as temporary:
            scratch = Path(temporary)
            # Go ignores a go.mod placed directly at the system temp root.
            work = scratch / "module"
            work.mkdir()
            env = dict(offline_environment(search_path), HOME=temporary, TMPDIR=temporary)
            if caches is not None:
                env.update(caches)
            else:
                env.update(GOPATH=str(scratch / "gopath"), GOCACHE=str(scratch / "build-cache"),
                           GOMODCACHE=str(scratch / "module-cache"))
                if "GOMAXPROCS" in os.environ:
                    env["GOMAXPROCS"] = os.environ["GOMAXPROCS"]

            def run(*args):
                return subprocess.run(args, cwd=work, env=env, check=True, text=True,
                                      capture_output=True, timeout=120).stdout.strip()

            version = run("go", "version")
            if version != tools["go"]["version"]:
                raise ValueError(f"unexpected Go version: {version}")
            if run("go", "env", "GOROOT") != str(ROOT):
                raise ValueError(f"Go did not select the installed GOROOT: {ROOT}")
            release = tools["go"]["version"].split()[2].removeprefix("go")
            (work / "go.mod").write_text(f"module example.invalid/imagecheck\n\ngo {release}\n")
            main = work / "main.go"
            main.write_text('package main\nimport "strings"\nfunc upper(s string) string {return strings.ToUpper(s)}\n'
                            'func main() {println(upper("go"))}\n')
            (work / "main_test.go").write_text('package main\nimport "testing"\n'
                                              'func TestUpper(t *testing.T) {\n'
                                              '    if upper("go") != "GO" { t.Fatal("upper failed") }\n}\n')
            run("gofmt", "-w", "main.go", "main_test.go")
            if '\nfunc upper(s string) string { return strings.ToUpper(s) }\n' not in main.read_text():
                raise ValueError("gofmt did not format the image check fixture")
            run("go", "build", "-o", "imagecheck", ".")
            run("go", "test", "-count=1", ".")
        return {"passed": True, "version": version}
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        detail = (error.stderr or error.stdout) if isinstance(error, subprocess.CalledProcessError) else str(error)
        return {"passed": False, "error": (detail or str(error))[:2000]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--install", action="store_true")
    action.add_argument("--probe", action="store_true")
    parser.add_argument("--reuse-verified", action="store_true",
                        help="with --install, accept only an unchanged copy of the verified archive")
    args = parser.parse_args()
    if args.reuse_verified and not args.install:
        parser.error("--reuse-verified requires --install")
    manifest = json.loads(MANIFEST.read_text())
    if args.install:
        install(manifest, reuse_verified=args.reuse_verified)
        return 0
    report = probe(manifest)
    print(json.dumps(report, sort_keys=True))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
