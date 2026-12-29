#!/usr/bin/env python3
"""Install or exercise the pinned Go toolchain in Linux job images."""

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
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


def install(manifest, image=Path("/")):
    if os.geteuid() != 0:
        raise PermissionError("Go image installation must run as root")
    archive = validate(manifest)
    destination = image / ROOT.relative_to("/")
    bin_dir = image / BIN.relative_to("/")
    # Refuse to overlay an older install or reuse aliases that might still point to it.
    for path in (destination, *(bin_dir / name for name in NAMES)):
        if path.exists() or path.is_symlink():
            raise FileExistsError(f"refusing to overlay an existing Go path: {path}")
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
        for name in NAMES:
            path = staged / "bin" / name
            if (path.resolve() != staged.resolve() / "bin" / name
                    or not path.is_file() or not os.access(path, os.X_OK)):
                raise ValueError(f"Go archive lacks an executable bin/{name}")
        staged.rename(destination)
    for name in NAMES:
        (bin_dir / name).symlink_to(ROOT / "bin" / name)


def offline_environment(search_path):
    # Do not let a caller's workspace, go env file or toolchain selection
    # trigger downloads or change the compiler used by the image check.
    return {"PATH": search_path, "GOTOOLCHAIN": "local", "GOENV": "off", "GOWORK": "off",
            "GOPROXY": "off", "GOSUMDB": "off", "GOVCS": "*:off", "CGO_ENABLED": "0"}


def probe(manifest):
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

        with tempfile.TemporaryDirectory(prefix="go-image-check-", dir=os.environ.get("TMPDIR")) as temporary:
            scratch = Path(temporary)
            # Go ignores a go.mod placed directly at the system temp root.
            work = scratch / "module"
            work.mkdir()
            env = dict(offline_environment(search_path), HOME=temporary, TMPDIR=temporary,
                       GOPATH=str(scratch / "gopath"), GOCACHE=str(scratch / "build-cache"),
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
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        detail = (error.stderr or error.stdout) if isinstance(error, subprocess.CalledProcessError) else str(error)
        return {"passed": False, "error": (detail or str(error))[:2000]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--install", action="store_true")
    action.add_argument("--probe", action="store_true")
    args = parser.parse_args()
    manifest = json.loads(MANIFEST.read_text())
    if args.install:
        install(manifest)
        return 0
    report = probe(manifest)
    print(json.dumps(report, sort_keys=True))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
