#!/usr/bin/env python3
"""The pinned Android SDK, NDK and Java checks of the tenant and per-job images.

Only the image for our own x86-64 servers contains Google's packages, so every
part here belongs to the tenant role: toolchain.json pins the archives, and
script/tenant-image/install-guest.py runs --install and --probe.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.request
from xml.sax.saxutils import escape, quoteattr

HERE = Path(__file__).resolve().parent
NAME = "android-sdk"
ROLE = "tenant"
ROOT = "/usr/local/lib/motor/android-sdk"
REPOSITORY = "https://dl.google.com/android/repository/"
JDK_PACKAGE = "openjdk-21-jdk-headless"
JAVA_MAJOR = "21"
NDK = "ndk/29.0.14206865"
CMAKE = "4.1.2"
API_LEVEL = 26
ENVIRONMENT = {
    "ANDROID_HOME": ROOT,
    "ANDROID_NDK_HOME": ROOT + "/" + NDK,
    "JAVA_HOME": "/usr/lib/jvm/java-21-openjdk-amd64",
}
PACKAGES = ("build-tools;37.0.0", "cmake;" + CMAKE, "cmdline-tools;22.0", "ndk;29.0.14206865",
            "platform-tools", "platforms;android-37.2")
# Rust target -> (clang's target name, ELF machine number).
TARGETS = {
    "aarch64-linux-android": ("aarch64-linux-android", 183),
    "armv7-linux-androideabi": ("armv7a-linux-androideabi", 40),
    "x86_64-linux-android": ("x86_64-linux-android", 62),
}
# The system paths a Linux job sees, as SYSTEM_READ_PATHS in
# crates/motor-runner/src/isolation.rs binds them. A test compares both lists.
JOB_SYSTEM_PATHS = (
    "/usr", "/bin", "/lib", "/lib64", "/etc/ld.so.cache", "/etc/passwd", "/etc/group",
    "/etc/nsswitch.conf", "/etc/alternatives", "/etc/ssl/certs", "/etc/ssl/openssl.cnf",
    "/etc/fonts", "/etc/java-21-openjdk",
)


def validate(manifest):
    spec = manifest.get("tools", {}).get(NAME, {})
    packages = spec.get("packages", {})
    if (spec.get("roles") != [ROLE] or spec.get("version") != "22.0"
            or spec.get("path") != ROOT + "/cmdline-tools/22.0/bin/sdkmanager"
            or spec.get("digest_source") != REPOSITORY + "repository2-3.xml"
            or not re.fullmatch(r"[a-f0-9]{40}", spec.get("license_sha1", ""))
            or sorted(packages) != sorted(PACKAGES)):
        raise ValueError("invalid pinned Android SDK layout")
    for name, package in packages.items():
        # Google's own file name for the command-line tools ends in _latest,
        # but the build number before it makes that URL one fixed release.
        if (not re.fullmatch(re.escape(REPOSITORY) + r"[A-Za-z0-9._-]*\d[A-Za-z0-9._-]*\.zip", package.get("url", ""))
                or not re.fullmatch(r"[a-f0-9]{64}", package.get("sha256", ""))
                or not re.fullmatch(r"[a-f0-9]{40}", package.get("sha1", ""))
                or type(package.get("size")) is not int
                or not re.fullmatch(r"\d+(?:\.\d+){0,2}", package.get("revision", ""))
                or not isinstance(package.get("archive_root"), str) or not package.get("display_name")):
            raise ValueError("invalid pinned Android SDK package: " + name)
    apt = manifest["apt_packages"]
    if (JDK_PACKAGE not in apt["by_role"][ROLE] or JDK_PACKAGE in apt["required"]
            or any(JDK_PACKAGE in names for role, names in apt["by_role"].items() if role != ROLE)):
        raise ValueError(f"{JDK_PACKAGE} must be a {ROLE}-only package")
    for role, environment in manifest["job_environment_by_role"].items():
        effective = {**manifest["job_environment"], **environment}
        for name, value in ENVIRONMENT.items():
            if name not in effective or effective[name] != (value if role == ROLE else None):
                raise ValueError(f"invalid {role} job environment: {name}")
    if manifest.get("rust_targets_by_role") != {ROLE: {manifest["rust_default"]: sorted(TARGETS)}}:
        raise ValueError("the default Rust toolchain needs exactly the Android targets, in the tenant role only")


def fetch(package, destination):
    hasher = hashlib.sha256()
    with urllib.request.urlopen(package["url"], timeout=60) as source, destination.open("wb") as target:
        while chunk := source.read(1024 * 1024):
            hasher.update(chunk)
            target.write(chunk)
    if destination.stat().st_size != package["size"] or hasher.hexdigest() != package["sha256"]:
        raise ValueError("Android SDK archive SHA-256 or size mismatch: " + package["url"])


def package_xml(name, package):
    """The package.xml sdkmanager 22.0 writes, without the licence text: the
    SDK reads its accepted licences from licenses/ instead."""
    details = '<type-details xsi:type="generic:genericDetailsType"/>'
    if "platform" in package:
        platform = package["platform"]
        details = ('<type-details xsi:type="sdk:platformDetailsType">'
                   f'<api-level>{escape(platform["api_level"])}</api-level><codename></codename>'
                   f'<extension-level>{int(platform["extension_level"])}</extension-level>'
                   f'<base-extension>true</base-extension><layoutlib api="{int(platform["layoutlib_api"])}"/>'
                   '</type-details>')
    revision = "".join(f"<{tag}>{part}</{tag}>"
                       for tag, part in zip(("major", "minor", "micro"), package["revision"].split(".")))
    return ('<?xml version="1.0" encoding="UTF-8" standalone="yes"?>\n'
            '<common:repository xmlns:common="http://schemas.android.com/repository/android/common/02"'
            ' xmlns:generic="http://schemas.android.com/repository/android/generic/02"'
            ' xmlns:sdk="http://schemas.android.com/sdk/android/repo/repository2/04"'
            ' xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">'
            '<license id="android-sdk-license" type="text"/>'
            f'<localPackage path={quoteattr(name)} obsolete="false">{details}<revision>{revision}</revision>'
            f'<display-name>{escape(package["display_name"])}</display-name>'
            '<uses-license ref="android-sdk-license"/></localPackage></common:repository>\n')


def size_kib(root):
    return int(subprocess.check_output(["du", "-sk", str(root)], text=True).split()[0])


def install(manifest, install_root=""):
    """Unpack the pinned archives into the folders sdkmanager would use.

    sdkmanager itself installs only what Google's live list offers, so the
    archives are laid out here. The finished tree appears with one rename."""
    spec = manifest["tools"][NAME]
    destination = Path(install_root + ROOT)
    if destination.exists():
        raise ValueError(f"Android SDK already exists: {destination}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    sizes = {}
    previous = os.umask(0o022)
    try:
        with tempfile.TemporaryDirectory(prefix=".android-sdk-", dir=destination.parent) as staging, \
             tempfile.TemporaryDirectory(prefix="android-sdk-", dir=os.environ.get("TMPDIR")) as downloads:
            sdk = Path(staging, "sdk")
            sdk.mkdir()
            for index, (name, package) in enumerate(sorted(spec["packages"].items())):
                archive, unpacked = Path(downloads, "archive.zip"), Path(staging, f"unpacked-{index}")
                fetch(package, archive)
                subprocess.run(["unzip", "-q", str(archive), "-d", str(unpacked)], check=True)
                archive.unlink()
                target = sdk.joinpath(*name.split(";"))
                target.parent.mkdir(parents=True, exist_ok=True)
                (unpacked / package["archive_root"]).rename(target)
                (target / "package.xml").write_text(package_xml(name, package))
                sizes[name] = size_kib(target)
            licenses = sdk / "licenses"
            licenses.mkdir()
            # The same bytes sdkmanager writes when the licence is accepted.
            (licenses / "android-sdk-license").write_text("\n" + spec["license_sha1"])
            sdk.rename(destination)
    finally:
        os.umask(previous)
    print(f"Android SDK installed sizes in KiB: {json.dumps(sizes, sort_keys=True)}; "
          f"{size_kib(destination)} together", flush=True)
    return sizes


def hidden_links(root, visible=JOB_SYSTEM_PATHS, install_root=""):
    """Symlinks below root that lead outside the paths a job sees. Such a file
    works in the image build and is missing in every job."""
    def seen(path):
        return any(path == name or path.startswith(name + "/") for name in (install_root + entry for entry in visible))

    hidden = []
    for directory, directories, files in os.walk(root):
        for name in directories + files:
            path = os.path.join(directory, name)
            if os.path.islink(path):
                target = os.path.normpath(os.path.join(directory, os.readlink(path)))
                if not seen(target) or not seen(os.path.realpath(path)):
                    hidden.append(f"{path} -> {os.readlink(path)}")
    return sorted(hidden)


def installed_packages(listing):
    """The path and version columns of `sdkmanager --list_installed`."""
    rows = {}
    for line in re.split(r"[\r\n]+", listing):
        columns = [column.strip() for column in line.split("|")]
        if len(columns) == 4 and columns[0] != "Path" and not columns[0].startswith("---"):
            rows[columns[0]] = columns[1]
    return rows


def require_shared_library(path, machine):
    header = path.read_bytes()[:20]
    # e_type 3 is a shared object; both fields are little-endian on these ABIs.
    if (header[:4] != b"\x7fELF" or int.from_bytes(header[16:18], "little") != 3
            or int.from_bytes(header[18:20], "little") != machine):
        raise ValueError(f"not a shared library for ELF machine {machine}: {path.name}")


def probe(manifest, job=False, install_root=""):
    """Run every tool an Android build needs, and build for all three ABIs."""
    try:
        return {"passed": True, **qualify(manifest, job, install_root)}
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        detail = str(error)
        if isinstance(error, subprocess.CalledProcessError):
            detail += ": " + (error.stdout or "") + (error.stderr or "")
        return {"passed": False, "error": detail[:2000]}


def qualify(manifest, job, install_root):
    spec = manifest["tools"][NAME]
    environment = os.environ if job else ENVIRONMENT
    for name, expected in ENVIRONMENT.items():
        if environment.get(name) != expected:
            raise ValueError("missing or incorrect Android job variable: " + name)
        if not Path(install_root + expected).is_dir():
            raise ValueError(f"{name} names no folder: {expected}")
    java_home, sdk, ndk = (Path(install_root + ENVIRONMENT[name])
                           for name in ("JAVA_HOME", "ANDROID_HOME", "ANDROID_NDK_HOME"))
    hidden = hidden_links(java_home, install_root=install_root) + hidden_links(sdk, install_root=install_root)
    if hidden:
        raise ValueError("links lead outside the paths a job sees: " + "; ".join(hidden[:20]))
    if (sdk / "licenses/android-sdk-license").read_text().split() != [spec["license_sha1"]]:
        raise ValueError("the accepted Android SDK licence is missing")
    observed = {}
    with tempfile.TemporaryDirectory(prefix="android-sdk-probe-", dir=os.environ.get("TMPDIR")) as temporary:
        work = Path(temporary)
        # The tools write to $HOME/.android; keep that out of the image.
        env = {**os.environ, "HOME": temporary,
               **{name: install_root + value for name, value in ENVIRONMENT.items()}}

        def run(*command):
            result = subprocess.run([str(part) for part in command], env=env, cwd=work, check=True,
                                    capture_output=True, text=True, timeout=180)
            return (result.stdout + result.stderr).strip()

        def expect(name, pattern, *command):
            text = run(*command)
            line = next((line for line in text.splitlines() if re.fullmatch(pattern, line)), None)
            if line is None:
                raise ValueError(f"unexpected {name} version: {text[:200]}")
            observed[name] = line

        for name in ("java", "javac"):
            found = shutil.which(name, path=env.get("PATH"))
            if found is None or os.path.realpath(found) != os.path.realpath(java_home / "bin" / name):
                raise ValueError(f"{name} on PATH is {found}, not the one in JAVA_HOME")
        java_bin = java_home / "bin"
        expect("javac", rf"javac {JAVA_MAJOR}(?:\..*)?", java_bin / "javac", "-version")
        (work / "Hello.java").write_text(
            'public class Hello { public static void main(String[] a) { System.out.println("hello"); } }\n')
        run(java_bin / "javac", "Hello.java")
        run(java_bin / "jar", "--create", "--file", "hello.jar", "Hello.class")
        if run(java_bin / "java", "-cp", "hello.jar", "Hello") != "hello":
            raise ValueError("the compiled Java program printed something else")
        # Android's Gradle plugin builds a small system image with jlink.
        run(java_bin / "jlink", "--module-path", java_home / "jmods", "--add-modules", "java.base",
            "--output", "java-image")
        run(java_bin / "keytool", "-list", "-cacerts", "-storepass", "changeit")

        installed = installed_packages(run(sdk / "cmdline-tools/22.0/bin/sdkmanager", "--list_installed"))
        expected = {name: package["revision"] for name, package in spec["packages"].items()}
        if installed != expected:
            raise ValueError(f"sdkmanager lists {installed}, expected {expected}")
        observed["packages"] = installed
        build_tools = sdk / "build-tools/37.0.0"
        observed["aapt2"] = run(build_tools / "aapt2", "version")
        observed["d8"] = run(build_tools / "d8", "--version").splitlines()[0]
        observed["adb"] = run(sdk / "platform-tools/adb", "version").splitlines()[0]
        expect("cmake", r"cmake version " + re.escape(CMAKE) + r"(?:-g[0-9a-f]+)?",
               sdk / "cmake" / CMAKE / "bin/cmake", "--version")

        llvm = ndk / "toolchains/llvm/prebuilt/linux-x86_64/bin"
        rustc = (Path(install_root + manifest["layout_by_role"][ROLE]["host"]["rustup_home"])
                 / "toolchains" / manifest["rust_default"] / "bin/rustc")
        (work / "probe.c").write_text("#include <android/log.h>\n#include <string.h>\n"
                                      "int motor_probe(const char *text) {\n"
                                      '  __android_log_print(ANDROID_LOG_INFO, "motor", "%s", text);\n'
                                      "  return (int)strlen(text);\n}\n")
        (work / "probe.rs").write_text(
            "#[no_mangle]\npub extern \"C\" fn motor_probe(value: u32) -> usize { value.to_string().len() }\n")
        for target, (clang_target, machine) in TARGETS.items():
            clang = llvm / f"{clang_target}{API_LEVEL}-clang"
            libraries = work / f"c-{target}.so", work / f"rust-{target}.so"
            run(clang, "-shared", "-fPIC", "probe.c", "-llog", "-o", libraries[0])
            if not Path(run(rustc, "--print", "target-libdir", "--target", target)).is_dir():
                raise ValueError("missing Rust target: " + target)
            run(rustc, "--edition=2021", "--crate-type=cdylib", "--target", target, "-C", f"linker={clang}",
                "probe.rs", "-o", libraries[1])
            for library in libraries:
                require_shared_library(library, machine)
                if "motor_probe" not in run(llvm / "llvm-nm", "--dynamic", "--defined-only", library):
                    raise ValueError("the exported function is missing: " + library.name)
    return observed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group(required=True)
    modes.add_argument("--install", action="store_true")
    modes.add_argument("--probe", action="store_true")
    parser.add_argument("--job", action="store_true", help="with --probe: take the variables from the environment")
    parser.add_argument("--manifest", type=Path, default=HERE / "toolchain.json")
    parser.add_argument("--install-root", default="", help="prefix for every image path; the image itself uses none")
    args = parser.parse_args()
    manifest = json.loads(args.manifest.read_text())
    validate(manifest)
    if args.install:
        install(manifest, args.install_root)
        return
    result = probe(manifest, args.job, args.install_root)
    print(json.dumps(result, sort_keys=True))
    if not result["passed"]:
        sys.exit(1)


if __name__ == "__main__":
    main()
