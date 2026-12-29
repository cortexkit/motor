"""Packs and verifies ck-motor's release files on the release runners.

Each target's file is a ZIP holding only the program and the license texts of
everything in it (`THIRD-PARTY-NOTICES.md`), with a `.zip.sha256` sidecar. On
macOS both are inside an app, which the release workflow makes.
`ck setup` installs from them and reads `release-manifest.json` for the oldest
core and the databases. The release also carries the module's documentation
page, `module-motor.md`, with its own `.sha256` sidecar: the documentation site
takes each module's page from its newest release.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile
from zipfile import ZIP_DEFLATED, BadZipFile, ZipFile


BINARY = "ck-motor"
# The license texts of everything in the program, written by the shared
# third-party-notices step of the release workflow before packing. It isn't the
# file of the same name at the root of this repository, which lists what was
# copied into the source tree.
NOTICES = "THIRD-PARTY-NOTICES.md"
# The macOS app around the program. Its name is the one that the shared
# macos-module-app step gives it.
MACOS_APP = "CortexKit.app/Contents"
MODULE_ID = "motor"
# The packages of one release, as in the matrix of .github/workflows/release.yml.
TARGETS = ("darwin-arm64", "darwin-x64", "linux-x64", "linux-arm64", "windows-x64", "windows-arm64")
TRIPLET = r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"
# `ck upgrade` copies the databases named here before an update that changes
# their format number. ck-motor keeps its records in its own journal files and
# has no database.
STORES: dict[str, int] = {}
FLOOR_VARIABLE = "MOTOR_REQUIRES_CORE"
PAGE = f"module-{MODULE_ID}.md"
CAUSES = f"causes-{MODULE_ID}.json"
# The Visual C++ runtime DLLs a Windows binary must not load, directly or
# delay-loaded: a clean Windows install lacks them, and the binary would stop
# before `main`. The C runtime is linked in statically instead (see
# `build_paths.py`). The Universal CRT (`api-ms-win-crt-*`, `ucrtbase.dll`)
# ships with Windows 10 and later and stays allowed; its debug build doesn't.
WINDOWS_RUNTIME = re.compile(
    r"(?:vcruntime|msvcp|msvcr|concrt|vcomp|vccorlib)[0-9][^.]*\.dll|ucrtbased\.dll", re.I
)


def archive_path(directory, target):
    return directory / f"{BINARY}-{target}.zip"


def target_causes_path(directory, target):
    return directory / f"causes-{MODULE_ID}-{target}.json"


def member_names(target):
    """Where a target's ZIP has the program and the license texts."""
    if target.startswith("darwin-"):
        return f"{MACOS_APP}/MacOS/{BINARY}", f"{MACOS_APP}/Resources/{NOTICES}"
    return f"{BINARY}.exe" if target.startswith("windows-") else BINARY, NOTICES


def pack(args):
    name, _ = member_names(args.target)
    args.directory.mkdir(parents=True, exist_ok=True)
    with ZipFile(archive_path(args.directory, args.target), "x", ZIP_DEFLATED) as archive:
        archive.write(args.source / name, arcname=name)
        archive.write(args.source / NOTICES, arcname=NOTICES)


def checksum(path, name=None):
    """The sidecar line for `path`, naming it `name` (its own name by default)."""
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return f"{digest.hexdigest()}  {name or path.name}\n".encode("ascii")


def archive_member(archive, target):
    names = member_names(target)
    entries = {entry.filename: entry for entry in archive.infolist()}
    if target.startswith("darwin-"):
        # The shared step's check mode already refused anything else in the app.
        inventory = all(name in entries for name in names) and all(
            name.startswith(f"{MACOS_APP.split('/')[0]}/") for name in entries
        )
    else:
        inventory = tuple(entry.filename for entry in archive.infolist()) == names
    if not inventory or not all(entries[name].file_size for name in names):
        raise ValueError(f"{archive.filename}: expected only a nonempty {' and '.join(names)}")
    member = entries[names[0]]
    if not target.startswith("windows-"):
        mode = member.external_attr >> 16
        if not stat.S_ISREG(mode) or not mode & stat.S_IXUSR:
            raise ValueError(f"{archive.filename}: {names[0]} must be a regular executable")
    return member


def unpack_program(archive, member, target, scratch):
    """Unpacks what is needed to run the program, and returns its path. The `ck-`
    names are kept for installed programs, so it runs under a `ckdev-` name."""
    if target.startswith("darwin-"):
        # macOS ends a program that was copied out of its signed app.
        archive.extractall(scratch)
        app = scratch / f"ckdev-{MODULE_ID}.app"
        (scratch / MACOS_APP.split("/")[0]).rename(app)
        executable = app / Path(member.filename).relative_to(MACOS_APP.split("/")[0])
    else:
        executable = scratch / f"ckdev-{member.filename.removeprefix('ck-')}"
        with archive.open(member) as source, executable.open("xb") as destination:
            shutil.copyfileobj(source, destination)
    executable.chmod(0o755)
    return executable


def probe(path, flag, *, text=True):
    # The daemon gives the module its id; without one, ck-motor uses another id
    # that no installation has.
    environment = {**os.environ, "SUBC_MODULE_ID": MODULE_ID}
    output = subprocess.check_output([str(path), flag], text=text, timeout=15, env=environment)
    return output.strip() if text else output


def validate_causes(payload, source):
    def reject_constant(token):
        raise ValueError(f"{token} is not valid JSON")

    try:
        document = json.loads(payload.decode("utf-8"), parse_constant=reject_constant)
    except ValueError as error:
        raise ValueError(f"{source}: invalid --causes UTF-8 JSON: {error}") from error
    if not isinstance(document, dict):
        raise ValueError(f"{source}: --causes must be a JSON object")
    if document.get("schema") != "cortexkit.causes/v1":
        raise ValueError(f"{source}: --causes schema must be cortexkit.causes/v1")
    if document.get("owner") != MODULE_ID:
        raise ValueError(f"{source}: --causes owner must be {MODULE_ID}")
    causes = document.get("causes")
    if not isinstance(causes, list) or not causes:
        raise ValueError(f"{source}: --causes must contain a nonempty causes array")


def verify_target(args):
    """Checks what the archived program reports before staging its causes list
    and writing the ZIP's checksum."""
    validate_revision(args.revision)
    path = archive_path(args.directory, args.target)
    with tempfile.TemporaryDirectory() as scratch, ZipFile(path) as archive:
        member = archive_member(archive, args.target)
        executable = unpack_program(archive, member, args.target, Path(scratch))
        version = probe(executable, "--version")
        if version != f"{args.version} ({args.revision})":
            raise ValueError(f"{path}: unexpected --version for {args.version} at {args.revision}: {version!r}")
        manifest = json.loads(probe(executable, "--manifest"))
        if manifest.get("module_id") != MODULE_ID or manifest.get("module_version") != args.version:
            raise ValueError(f"{path}: --manifest must declare {MODULE_ID} {args.version}")
        provenance = manifest.get("provenance", {})
        lock = hashlib.sha256(args.lockfile.read_bytes()).hexdigest()
        for field, expected in (("build_git_sha", args.revision), ("build_lock_digest", lock)):
            if provenance.get(field) != expected:
                raise ValueError(f"{path}: --manifest reports {field} {provenance.get(field)!r}, expected {expected}")
        causes = probe(executable, "--causes", text=False)
        validate_causes(causes, path)
        print(f"{path.name}: {version}")
    target_causes_path(args.directory, args.target).write_bytes(causes)
    path.with_suffix(".zip.sha256").write_bytes(checksum(path))


def linux_problems(program_headers, dynamic):
    """Why a Linux program isn't static, if it isn't, from
    `readelf --wide --program-headers` and `readelf --wide --dynamic`."""
    if not re.search(r"^\s+LOAD\s", program_headers, re.M):
        return ["has no loadable part"]
    problems = [f"loads {library}" for library in
                re.findall(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]", dynamic)]
    if re.search(r"^\s+INTERP\s", program_headers, re.M):
        problems.append("needs a dynamic loader")
    return problems


def check_linux(args):
    """Refuses a Linux program that isn't static. It must run on every
    distribution, whatever its C library."""
    readelf = lambda flag: subprocess.check_output(
        ["readelf", "--wide", flag, "--", str(args.binary)], env=dict(os.environ, LC_ALL="C"), text=True
    )
    problems = linux_problems(readelf("--program-headers"), readelf("--dynamic"))
    if problems:
        raise ValueError(f"{args.binary}: {'; '.join(problems)}")
    print(f"{args.binary}: static, loads nothing")


def check_macos(args):
    """Requires a thin Mach-O program that loads only macOS system libraries."""
    environment = dict(os.environ, LC_ALL="C")
    archs = subprocess.check_output(
        ["lipo", "-archs", str(args.binary)], env=environment, text=True
    ).split()
    if archs != [args.arch]:
        raise ValueError(f"{args.binary}: expected only {args.arch}, found {archs}")
    lines = subprocess.check_output(
        ["otool", "-L", str(args.binary)], env=environment, text=True
    ).splitlines()
    if len(lines) < 2 or lines[0] != f"{args.binary}:":
        raise ValueError(f"{args.binary}: otool did not list the program's libraries")
    for line in lines[1:]:
        library, separator, versions = line.strip().rpartition(" (compatibility version ")
        if not separator or not versions.endswith(")"):
            raise ValueError(f"{args.binary}: unexpected otool output: {line!r}")
        if not library.startswith(("/usr/lib/", "/System/Library/")) or ".." in library.split("/"):
            raise ValueError(f"{args.binary}: loads a non-system library: {library}")
        print(f"{args.binary}: loads {library}")


def pe_imports(data):
    """The DLLs a PE file imports, as `(name, delayed)` pairs in file order:
    its import directory, then its delay-load import directory."""
    u16 = lambda offset: int.from_bytes(data[offset:offset + 2], "little")
    u32 = lambda offset: int.from_bytes(data[offset:offset + 4], "little")
    u64 = lambda offset: int.from_bytes(data[offset:offset + 8], "little")
    if data[:2] != b"MZ":
        raise ValueError("not a PE file: no MZ header")
    header = u32(0x3C)
    if data[header:header + 4] != b"PE\0\0":
        raise ValueError("not a PE file: no PE signature")
    sections = u16(header + 6)
    optional = header + 24
    magic = u16(optional)
    if magic == 0x20B:
        image_base, count, directories = u64(optional + 24), u32(optional + 108), optional + 112
    elif magic == 0x10B:
        image_base, count, directories = u32(optional + 28), u32(optional + 92), optional + 96
    else:
        raise ValueError(f"not a PE file: optional header magic {magic:#x}")
    table = optional + u16(header + 20)
    spans = [
        (u32(entry + 12), max(u32(entry + 8), u32(entry + 16)), u32(entry + 20))
        for entry in (table + 40 * index for index in range(sections))
    ]

    def offset_of(rva):
        for address, size, raw in spans:
            if address <= rva < address + size:
                return raw + rva - address
        raise ValueError(f"address {rva:#x} is outside every section")

    def name_at(rva):
        start = offset_of(rva)
        end = data.index(b"\0", start)
        return data[start:end].decode("ascii")

    def directory(index):
        return u32(directories + 8 * index) if index < count else 0

    imports = []
    # Each import descriptor is 20 bytes, its DLL name's address at 12; a
    # zeroed descriptor ends the list.
    if rva := directory(1):
        entry = offset_of(rva)
        while any(data[entry:entry + 20]):
            imports.append((name_at(u32(entry + 12)), False))
            entry += 20
    # Each delay-load descriptor is 32 bytes, its DLL name's address at 4. Its
    # attributes' low bit says addresses are relative; an old linker wrote
    # virtual addresses instead, which count from the image base.
    if rva := directory(13):
        entry = offset_of(rva)
        while name := u32(entry + 4):
            relative = u32(entry) & 1
            imports.append((name_at(name if relative else name - image_base), True))
            entry += 32
    return imports


def windows_problems(imports):
    """Why a Windows binary with these imports breaks the release's rules."""
    return sorted({
        f"{'delay-loads' if delayed else 'loads'} {name}"
        for name, delayed in imports
        if WINDOWS_RUNTIME.fullmatch(name)
    })


def check_windows(args):
    """Refuses a Windows binary that loads the Visual C++ runtime, directly or
    delay-loaded, and prints what it loads."""
    imports = pe_imports(args.binary.read_bytes())
    listed = ", ".join(f"{name}{' (delayed)' if delayed else ''}" for name, delayed in imports)
    print(f"{args.binary}: loads {listed or 'nothing'}")
    problems = windows_problems(imports)
    if problems:
        raise ValueError(f"{args.binary}: {'; '.join(problems)}")


def validate_revision(revision):
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("expected a full 40-character Git commit SHA")


def core_floor():
    floor = os.environ.get(FLOOR_VARIABLE, "")
    if not re.fullmatch(TRIPLET, floor):
        raise ValueError(f"{FLOOR_VARIABLE} must be the oldest core as MAJOR.MINOR.PATCH, not {floor!r}")
    return floor


def assemble(args):
    """Assembles the verified ZIPs and sidecars, their shared causes list,
    the release manifest and the documentation page."""
    floor = core_floor()
    page = args.page.read_text(encoding="utf-8")
    if not page.strip():
        raise ValueError(f"{args.page}: the documentation page is empty")
    archives = [archive_path(args.directory, target) for target in TARGETS]
    causes_paths = [target_causes_path(args.directory, target) for target in TARGETS]
    expected = ({path.name for path in archives} | {f"{path.name}.sha256" for path in archives}
                | {path.name for path in causes_paths})
    actual = {path.name for path in args.directory.iterdir()}
    if actual != expected:
        raise ValueError(f"wrong asset inventory: missing {sorted(expected - actual)}; unexpected {sorted(actual - expected)}")
    reference, *others = causes_paths
    causes = reference.read_bytes()
    validate_causes(causes, reference)
    for path in others:
        candidate = path.read_bytes()
        validate_causes(candidate, path)
        if candidate != causes:
            raise ValueError(f"{path}: --causes output differs from {reference.name}")
    args.output.mkdir(parents=True)
    for target, path in zip(TARGETS, archives):
        sidecar = path.with_suffix(".zip.sha256")
        if sidecar.read_bytes() != checksum(path):
            raise ValueError(f"{sidecar}: checksum does not match the ZIP")
        with ZipFile(path) as archive:
            archive_member(archive, target)
            if archive.testzip() is not None:
                raise ValueError(f"{path}: ZIP integrity check failed")
        shutil.copyfile(path, args.output / path.name)
        shutil.copyfile(sidecar, args.output / sidecar.name)

    shutil.copyfile(args.page, args.output / PAGE)
    (args.output / f"{PAGE}.sha256").write_bytes(checksum(args.page, PAGE))
    causes_path = args.output / CAUSES
    causes_path.write_bytes(causes)
    (args.output / f"{CAUSES}.sha256").write_bytes(checksum(causes_path))

    # The job journal belongs to the original computer. Replaying it on a
    # replacement could send an old cancellation to a build server. Task
    # folders are absolute paths, so keep the new computer's own list.
    manifest = {
        "requires_core": floor,
        "stores": STORES,
        "restore": {"how": "nothing", "keep_settings": ["/worktree_roots"]},
    }
    (args.output / "release-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(f"Verified {len(archives)} ZIPs and sidecars; prepared {len(list(args.output.iterdir()))} files in {args.output}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    packing = commands.add_parser("pack")
    packing.add_argument("source", type=Path)
    packing.add_argument("directory", type=Path)
    packing.add_argument("target", choices=[target for target in TARGETS if not target.startswith("darwin-")])
    verification = commands.add_parser("verify-target")
    verification.add_argument("directory", type=Path)
    verification.add_argument("target", choices=TARGETS)
    verification.add_argument("version")
    verification.add_argument("revision")
    verification.add_argument("--lockfile", type=Path, default=Path("Cargo.lock"))
    assembly = commands.add_parser("assemble")
    assembly.add_argument("directory", type=Path)
    assembly.add_argument("output", type=Path)
    assembly.add_argument("--page", type=Path, required=True)
    linux = commands.add_parser("check-linux")
    linux.add_argument("binary", type=Path)
    macos = commands.add_parser("check-macos")
    macos.add_argument("binary", type=Path)
    macos.add_argument("arch", choices=("arm64", "x86_64"))
    windows = commands.add_parser("check-windows")
    windows.add_argument("binary", type=Path)
    args = parser.parse_args()
    try:
        if args.command == "pack":
            pack(args)
        elif args.command == "verify-target":
            verify_target(args)
        elif args.command == "assemble":
            assemble(args)
        elif args.command == "check-linux":
            check_linux(args)
        elif args.command == "check-macos":
            check_macos(args)
        elif args.command == "check-windows":
            check_windows(args)
    except (BadZipFile, KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"release assets: {error}\n")


if __name__ == "__main__":
    main()
