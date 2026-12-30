"""Exercises scripts/release without compiling Rust: a small Python stand-in
plays ck-motor, and another one plays Cargo."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts/release"))
try:
    import assets
    import build_paths
finally:
    sys.path.pop(0)

REVISION = "a" * 40
VERSION = "0.1.0"
TARGETS = ("darwin-arm64", "darwin-x64", "linux-x64", "linux-arm64", "windows-x64", "windows-arm64")
CAUSES = (b' {\r\n  "schema": "cortexkit.causes/v1", "owner": "motor",\r\n'
          b'  "causes": [{"code": "fixture", "group": "other", "about": "caf\xc3\xa9"}]\r\n}\r\n')
EMPTY_CAUSES = b'{"schema":"cortexkit.causes/v1","owner":"motor","causes":[]}'


def scratch_directory(test):
    scratch = Path(os.environ.get("TMPDIR", ROOT / "target/scratch"))
    scratch.mkdir(parents=True, exist_ok=True)
    directory = tempfile.TemporaryDirectory(prefix="release-", dir=scratch)
    test.addCleanup(directory.cleanup)
    return Path(directory.name)


class ReleaseAssets(unittest.TestCase):
    def setUp(self):
        self.root = scratch_directory(self)
        self.source = self.root / "source"
        self.source.mkdir()
        (self.source / "THIRD-PARTY-NOTICES.md").write_text("# Third-party notices\n", encoding="utf-8")
        self.built = self.root / "built"
        self.page = self.root / "motor.md"
        self.page.write_text("# Remote Builds\n", encoding="utf-8")
        self.lockfile = self.root / "Cargo.lock"
        self.lockfile.write_bytes(b"lock fixture\n")
        self.lock_digest = hashlib.sha256(b"lock fixture\n").hexdigest()
        self.causes_bytes = CAUSES

    def pack(self, target):
        if target.startswith("darwin-"):
            # The release workflow's shared step makes this ZIP, on a Mac.
            self.built.mkdir(exist_ok=True)
            with ZipFile(self.built / f"ck-motor-{target}.zip", "w") as archive:
                archive.writestr("CortexKit.app/Contents/Info.plist", "stand-in")
                archive.write(self.source / "ck-motor", "CortexKit.app/Contents/MacOS/ck-motor")
                archive.write(self.source / "THIRD-PARTY-NOTICES.md",
                              "CortexKit.app/Contents/Resources/THIRD-PARTY-NOTICES.md")
            return
        assets.pack(argparse.Namespace(source=self.source, directory=self.built, target=target))

    def verify(self, target):
        assets.verify_target(argparse.Namespace(directory=self.built, target=target, revision=REVISION,
                                                version=VERSION, lockfile=self.lockfile))

    def build(self, target, *, version=VERSION, revision=REVISION, manifest_revision=REVISION, lock_digest=None):
        """A stand-in ck-motor for the release probes. Its manifest declares
        the module id `ck-motor` unless SUBC_MODULE_ID names another. Test
        programs may not run under a `ck-` name, which belongs to installed
        programs, so it insists on `ckdev-motor`, or on an app of that name around it."""
        manifest = {"module_id": "ck-motor", "module_version": version,
                    "provenance": {"build_git_sha": manifest_revision,
                                   "build_lock_digest": lock_digest or self.lock_digest}}
        binary = self.source / "ck-motor"
        binary.write_text(f'''#!{sys.executable}
import json, os, pathlib, sys
assert {{"ckdev-motor", "ckdev-motor.app"}} & set(pathlib.Path(sys.argv[0]).parts)
if sys.argv[1] == "--version":
    print("{version} ({revision})")
elif sys.argv[1] == "--manifest":
    manifest = {manifest!r}
    manifest["module_id"] = os.environ.get("SUBC_MODULE_ID", manifest["module_id"])
    print(json.dumps(manifest))
elif sys.argv[1] == "--causes":
    assert os.environ.get("SUBC_MODULE_ID") == "motor"
    sys.stdout.buffer.write({self.causes_bytes!r})
else:
    sys.exit(2)
''')
        binary.chmod(0o755)
        self.pack(target)

    def test_a_verified_archive_gets_its_checksum(self):
        for target in ("linux-x64", "darwin-arm64", "darwin-x64"):
            with self.subTest(target):
                self.build(target)
                self.verify(target)
                archive = self.built / f"ck-motor-{target}.zip"
                digest = hashlib.sha256(archive.read_bytes()).hexdigest()
                self.assertEqual(archive.with_suffix(".zip.sha256").read_text(), f"{digest}  {archive.name}\n")
                self.assertEqual((self.built / f"causes-motor-{target}.json").read_bytes(), CAUSES)

    def test_a_macos_package_holds_only_the_app(self):
        for target in ("darwin-arm64", "darwin-x64"):
            with self.subTest(target):
                self.build(target)
                with ZipFile(self.built / f"ck-motor-{target}.zip", "a") as archive:
                    archive.writestr("ck-motor", "beside the app")
                with self.assertRaisesRegex(ValueError, "expected only a nonempty CortexKit.app"):
                    self.verify(target)

    def test_a_binary_reporting_another_build_gets_no_checksum(self):
        cases = {
            "another version": {"version": "0.2.0"},
            "another revision": {"revision": "b" * 40},
            "no revision": {"revision": "unknown commit"},
            "another manifest revision": {"manifest_revision": "b" * 40},
            "another lock file": {"lock_digest": "c" * 64},
        }
        for index, (case, wrong) in enumerate(cases.items()):
            with self.subTest(case):
                self.built = self.root / f"built-{index}"
                self.build("linux-x64", **wrong)
                with self.assertRaisesRegex(ValueError, "ck-motor-linux-x64.zip"):
                    self.verify("linux-x64")
                self.assertEqual(list(self.built.glob("*.sha256")), [])
                self.assertEqual(list(self.built.glob("causes-motor-*.json")), [])

    def test_a_binary_reporting_bad_causes_leaves_only_the_zip(self):
        self.causes_bytes = EMPTY_CAUSES
        self.build("linux-x64")
        with self.assertRaisesRegex(ValueError, r"ck-motor-linux-x64\.zip: .*nonempty causes array"):
            self.verify("linux-x64")
        self.assertEqual([path.name for path in self.built.iterdir()], ["ck-motor-linux-x64.zip"])

    def make_inventory(self):
        for target in TARGETS:
            program = "ck-motor.exe" if target.startswith("windows-") else "ck-motor"
            path = self.source / program
            path.write_text(f"stand-in for {target}\n")
            path.chmod(0o755)
            self.pack(target)
            archive = self.built / f"ck-motor-{target}.zip"
            if not target.startswith("darwin-"):
                with ZipFile(archive) as zipped:
                    self.assertEqual(zipped.namelist(), [program, "THIRD-PARTY-NOTICES.md"])
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            archive.with_suffix(".zip.sha256").write_text(f"{digest}  {archive.name}\n")
            (self.built / f"causes-motor-{target}.json").write_bytes(CAUSES)

    def assemble(self, output, floor="1.2.3"):
        with patch.dict(os.environ, {"MOTOR_REQUIRES_CORE": floor}):
            assets.assemble(argparse.Namespace(directory=self.built, output=output, page=self.page))

    def test_a_release_holds_every_target_the_page_and_the_manifest(self):
        self.make_inventory()
        release = self.root / "release"
        self.assemble(release)
        names = [f"ck-motor-{target}.zip" for target in TARGETS] + ["module-motor.md", "causes-motor.json"]
        self.assertEqual({path.name for path in release.iterdir()},
                         {*names, *(f"{name}.sha256" for name in names), "release-manifest.json"})
        self.assertEqual((release / "release-manifest.json").read_text(),
                         '{\n  "requires_core": "1.2.3",\n  "stores": {},\n'
                         '  "restore": {\n    "how": "nothing",\n'
                         '    "keep_settings": [\n      "/worktree_roots"\n    ]\n  }\n}\n')
        page = release / "module-motor.md"
        self.assertEqual(page.read_bytes(), self.page.read_bytes())
        digest = hashlib.sha256(page.read_bytes()).hexdigest()
        self.assertEqual((release / "module-motor.md.sha256").read_text(), f"{digest}  module-motor.md\n")
        self.assertEqual((release / "causes-motor.json").read_bytes(), CAUSES)
        digest = hashlib.sha256(CAUSES).hexdigest()
        self.assertEqual((release / "causes-motor.json.sha256").read_bytes(), f"{digest}  causes-motor.json\n".encode())

    def test_restore_keeps_the_destination_computers_task_folders(self):
        self.make_inventory()
        release = self.root / "release"
        self.assemble(release)
        restore = json.loads((release / "release-manifest.json").read_bytes())["restore"]
        self.assertEqual(restore, {"how": "nothing", "keep_settings": ["/worktree_roots"]})
        schema = json.loads((ROOT / "crates/motor-module/src/managed_settings.schema.json").read_bytes())
        for pointer in restore["keep_settings"]:
            self.assertIn(pointer.removeprefix("/"), schema["properties"])

    def test_the_workflow_builds_what_a_release_holds(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        build, _ = workflow.split("\n  start-on-oldest-macos:\n", 1)
        built = re.findall(r"^ +- target: (\S+)$", build, re.M)
        self.assertEqual(built, list(assets.TARGETS))
        self.assertIn("- target: darwin-x64\n            runner: macos-15\n"
                      "            rust_target: x86_64-apple-darwin", build)
        self.assertEqual(build.count("          target: ${{ matrix.rust_target }}"), 2)

    @unittest.skipUnless(os.name == "posix", "the build guard runs under Bash")
    def test_only_the_intel_mac_cross_build_is_allowed(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        guard = re.search(r'case "\$RELEASE_TARGET:.*?esac', workflow, re.S).group()
        rows = re.findall(r"- target: (\S+)\n +runner: (\S+)\n +rust_target: (\S+)", workflow)
        self.assertEqual([row[0] for row in rows], list(TARGETS))
        for target, _, triple in rows:
            for host in ("X64", "ARM64"):
                for rust in (triple, "wrong-target"):
                    with self.subTest(target=target, host=host, rust=rust):
                        env = dict(os.environ, RELEASE_TARGET=target, RUNNER_ARCH=host, RUST_TARGET=rust)
                        result = subprocess.run(["bash", "-c", guard], env=env, capture_output=True)
                        expected = "ARM64" if target.startswith("darwin-") or target.endswith("arm64") else "X64"
                        self.assertEqual(result.returncode == 0, host == expected and rust == triple)

    def test_the_workflow_starts_both_macos_packages_natively(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        startup = workflow.split("\n  start-on-oldest-macos:\n", 1)[1].split("\n  assemble:\n", 1)[0]
        matrix = re.findall(r"^ +- runner: (\S+)\n +target: (\S+)\n +arch: (\S+)$", startup, re.M)
        self.assertEqual(matrix, [("macos-15", "darwin-arm64", "arm64"),
                                  ("macos-15-intel", "darwin-x64", "x86_64")])

    @unittest.skipUnless(os.name == "posix", "the release text step runs on Linux")
    def test_optional_install_and_guide_gate(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        block = workflow.split("- name: Use the optional installation instructions", 1)[1].split("run: |\n", 1)[1]
        command = block.split("\n      - name:", 1)[0]
        # The notes of the version being built, so that missing lines fail here
        # and not after every package was built.
        manifest = (ROOT / "crates/motor-module/Cargo.toml").read_text(encoding="utf-8")
        version = re.search(r'^version = "([^"]+)"$', manifest, re.M)[1]
        notes = Path(f".cortexkit/release-notes/v{version}.md")
        text = (ROOT / notes).read_text(encoding="utf-8")
        self.assertIn("`ck setup motor`", text)
        self.assertNotIn("`ck setup`", text)
        self.assertIn("does not grant server access", text)
        for checked, candidate, ok in [(text, text, True), ("no link", text, False),
                                       (text, "no link", False),
                                       (text, text.replace("ck setup motor", "ck setup"), False)]:
            with self.subTest(checked=checked, candidate=candidate):
                root = scratch_directory(self)
                (root / notes).parent.mkdir(parents=True)
                (root / notes).write_text(candidate, encoding="utf-8")
                (root / "release-text").mkdir()
                (root / "release-text/text.md").write_text("standard text\n" + checked, encoding="utf-8")
                result = subprocess.run(["bash", "-c", command],
                                        cwd=root, capture_output=True, text=True,
                                        env=dict(os.environ, VERSION=version))
                self.assertEqual(result.returncode == 0, ok, result.stderr)
                if ok:
                    self.assertEqual((root / "release-text/text.md").read_text(), text)

    def test_a_windows_package_holds_the_exe(self):
        (self.source / "ck-motor.exe").write_text("stand-in\n")
        self.pack("windows-x64")
        with ZipFile(self.built / "ck-motor-windows-x64.zip") as archive:
            self.assertEqual(assets.archive_member(archive, "windows-x64").filename, "ck-motor.exe")

    def test_assembly_refuses_a_missing_core_or_an_empty_page(self):
        self.make_inventory()
        for floor in ("", "0.25", "v0.25.19"):
            with self.subTest(floor=floor), self.assertRaisesRegex(ValueError, "MOTOR_REQUIRES_CORE must be"):
                self.assemble(self.root / "release", floor)
        self.page.write_text("\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "documentation page is empty"):
            self.assemble(self.root / "release")

    def test_assembly_refuses_a_corrupt_or_missing_file(self):
        self.make_inventory()
        (self.built / "ck-motor-linux-arm64.zip").write_bytes(b"not the archived binary")
        with self.assertRaisesRegex(ValueError, "ck-motor-linux-arm64.zip.sha256: checksum does not match"):
            self.assemble(self.root / "release")
        self.built = self.root / "built-missing"
        self.make_inventory()
        (self.built / "ck-motor-linux-arm64.zip.sha256").unlink()
        with self.assertRaisesRegex(ValueError, "wrong asset inventory: missing .*linux-arm64"):
            self.assemble(self.root / "release-missing")

    def test_assembly_requires_causes_from_every_target(self):
        self.make_inventory()
        (self.built / "causes-motor-windows-arm64.json").unlink()
        with self.assertRaisesRegex(ValueError, r"wrong asset inventory: missing .*causes-motor-windows-arm64\.json"):
            self.assemble(self.root / "release")

    def test_assembly_rejects_invalid_causes(self):
        self.make_inventory()
        staged = self.built / "causes-motor-linux-x64.json"
        cases = (
            (b"{", "UTF-8 JSON"),
            (CAUSES.replace(b"\xc3\xa9", b"\xff"), "UTF-8 JSON"),
            (CAUSES.decode("utf-8").encode("utf-16"), "UTF-8 JSON"),
            (b"[]", "JSON object"),
            (CAUSES.replace(b"causes/v1", b"causes/v2"), "schema must be"),
            (CAUSES.replace(b'"motor"', b'"other"'), "owner must be"),
            (CAUSES.replace(b'"causes"', b'"not_causes"'), "nonempty causes array"),
            (b'{"schema":"cortexkit.causes/v1","owner":"motor","causes":"bad"}', "nonempty causes array"),
            (EMPTY_CAUSES, "nonempty causes array"),
            (b'{"schema":"cortexkit.causes/v1","owner":"motor","causes":[NaN]}', "UTF-8 JSON"),
        )
        for payload, reason in cases:
            with self.subTest(payload=payload):
                staged.write_bytes(payload)
                with self.assertRaisesRegex(ValueError, rf"causes-motor-linux-x64\.json: .*{reason}"):
                    self.assemble(self.root / "release")

    def test_assembly_rejects_even_whitespace_differences_in_causes(self):
        self.make_inventory()
        (self.built / "causes-motor-windows-arm64.json").write_bytes(CAUSES.replace(b"\r\n", b"\n"))
        with self.assertRaisesRegex(ValueError, r"causes-motor-windows-arm64\.json: --causes output differs"):
            self.assemble(self.root / "release")

    # `readelf --wide` output for a static program, and what a program that
    # needs the computer's C library adds to it.
    HEADERS = """
Program Headers:
  Type           Offset   VirtAddr           PhysAddr           FileSiz  MemSiz   Flg Align
  LOAD           0x000000 0x0000000000000000 0x0000000000000000 0x4ef0b8 0x4ef0b8 R   0x1000
  DYNAMIC        0x1d0a40 0x00000000001d2a40 0x00000000001d2a40 0x000170 0x000170 RW  0x8
"""
    DYNAMIC = """
  Tag        Type                         Name/Value
 0x000000000000000c (INIT)               0x4000
 0x000000006ffffffb (FLAGS_1)            Flags: NOW PIE
"""

    def test_only_a_static_linux_program_passes(self):
        self.assertEqual(assets.linux_problems(self.HEADERS, self.DYNAMIC), [])
        interpreter = self.HEADERS + (
            "  INTERP         0x000318 0x0000000000000318 0x0000000000000318 0x00001c 0x00001c R   0x1\n"
            "      [Requesting program interpreter: /lib64/ld-linux-x86-64.so.2]\n")
        needed = self.DYNAMIC + " 0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]\n"
        self.assertEqual(assets.linux_problems(interpreter, needed), ["loads libc.so.6", "needs a dynamic loader"])
        # Output that names no segments says nothing about the program.
        self.assertEqual(assets.linux_problems("", ""), ["has no loadable part"])

    def check_macos(self, arch, archs, otool_output):
        binary = Path("CortexKit.app/Contents/MacOS/ck-motor")
        output = {("lipo", "-archs", str(binary)): archs,
                  ("otool", "-L", str(binary)): otool_output}
        with patch.object(assets.subprocess, "check_output", side_effect=lambda command, **_: output[tuple(command)]):
            assets.check_macos(argparse.Namespace(binary=binary, arch=arch))

    MACOS_HEADER = "CortexKit.app/Contents/MacOS/ck-motor:\n"
    MACOS_VERSIONS = " (compatibility version 1.0.0, current version 1.0.0)\n"

    def test_a_thin_macos_program_can_link_system_libraries(self):
        dependencies = self.MACOS_HEADER + "".join(f"\t{name}{self.MACOS_VERSIONS}" for name in (
            "/usr/lib/libSystem.B.dylib", "/System/Library/Frameworks/Security.framework/Versions/A/Security",
        ))
        for arch in ("arm64", "x86_64"):
            with self.subTest(arch):
                self.check_macos(arch, arch + "\n", dependencies)

    def test_a_macos_program_with_the_wrong_architecture_is_refused(self):
        for archs in ("arm64\n", "x86_64 arm64\n", ""):
            with self.subTest(archs), self.assertRaisesRegex(ValueError, "expected only x86_64"):
                self.check_macos("x86_64", archs, "")

    def test_a_macos_program_loading_a_non_system_library_is_refused(self):
        for library in ("/opt/homebrew/lib/libz.dylib", "/usr/local/lib/libssl.dylib", "@rpath/libssl.dylib",
                        "@loader_path/libssl.dylib", "/System/LibraryExtra/libssl.dylib",
                        "/usr/lib/../../usr/local/lib/libssl.dylib"):
            with self.subTest(library), self.assertRaisesRegex(ValueError, re.escape(library)):
                self.check_macos("x86_64", "x86_64\n", f"{self.MACOS_HEADER}\t{library}{self.MACOS_VERSIONS}")

    def test_macos_dependency_check_cannot_pass_without_a_library_list(self):
        for output in ("", self.MACOS_HEADER, self.MACOS_HEADER + "\tunknown field\n"):
            with self.subTest(output), self.assertRaisesRegex(ValueError, "otool"):
                self.check_macos("x86_64", "x86_64\n", output)

    @staticmethod
    def windows_binary(imports):
        """A minimal 64-bit PE file importing `imports`, each `(name, delayed)`
        or `(name, delayed, relative)`: one section at address 0x1000 holding
        the import descriptors at its start, the delay-load descriptors at
        0x200 and the names from 0x400. A delay-load descriptor that isn't
        relative names its DLL by virtual address, as old linkers wrote it, so
        the image base is one a 32-bit address can hold."""
        image_base, section_rva, raw = 0x40_0000, 0x1000, 0x200
        section = bytearray(0x1000)
        normal = [entry for entry in imports if not entry[1]]
        delayed = [entry for entry in imports if entry[1]]
        name_at = 0x400

        def name(text):
            nonlocal name_at
            start = name_at
            section[start:start + len(text) + 1] = text.encode("ascii") + b"\0"
            name_at += len(text) + 1
            return section_rva + start

        for index, (dll, *_rest) in enumerate(normal):
            section[20 * index + 12:20 * index + 16] = name(dll).to_bytes(4, "little")
            section[20 * index + 16:20 * index + 20] = (section_rva + 0x800).to_bytes(4, "little")
        for index, (dll, _, *relative) in enumerate(delayed):
            entry = 0x200 + 32 * index
            relative = relative[0] if relative else True
            address = name(dll) + (0 if relative else image_base)
            section[entry:entry + 4] = (1 if relative else 0).to_bytes(4, "little")
            section[entry + 4:entry + 8] = address.to_bytes(4, "little")
        header = bytearray(raw)
        header[0:2] = b"MZ"
        header[0x3C:0x40] = (0x40).to_bytes(4, "little")
        header[0x40:0x44] = b"PE\0\0"
        header[0x44:0x46] = (0x8664).to_bytes(2, "little")
        header[0x46:0x48] = (1).to_bytes(2, "little")
        header[0x54:0x56] = (240).to_bytes(2, "little")
        optional = 0x58
        header[optional:optional + 2] = (0x20B).to_bytes(2, "little")
        header[optional + 24:optional + 32] = image_base.to_bytes(8, "little")
        header[optional + 108:optional + 112] = (16).to_bytes(4, "little")
        if normal:
            header[optional + 120:optional + 124] = section_rva.to_bytes(4, "little")
        if delayed:
            header[optional + 216:optional + 220] = (section_rva + 0x200).to_bytes(4, "little")
        table = optional + 240
        header[table:table + 6] = b".idata"
        header[table + 8:table + 12] = len(section).to_bytes(4, "little")
        header[table + 12:table + 16] = section_rva.to_bytes(4, "little")
        header[table + 16:table + 20] = len(section).to_bytes(4, "little")
        header[table + 20:table + 24] = raw.to_bytes(4, "little")
        return bytes(header + section)

    def test_a_windows_binary_with_a_static_runtime_passes(self):
        imports = [("KERNEL32.dll", False), ("api-ms-win-crt-runtime-l1-1-0.dll", False),
                   ("ucrtbase.dll", False), ("bcrypt.dll", True), ("msvcrt.dll", True, False)]
        found = assets.pe_imports(self.windows_binary(imports))
        self.assertEqual(found, [("KERNEL32.dll", False), ("api-ms-win-crt-runtime-l1-1-0.dll", False),
                                 ("ucrtbase.dll", False), ("bcrypt.dll", True), ("msvcrt.dll", True)])
        self.assertEqual(assets.windows_problems(found), [])

    def test_a_windows_binary_loading_the_visual_cpp_runtime_is_refused(self):
        cases = {
            # A plain MSVC build, which links the runtime dynamically.
            "imported": (("VCRUNTIME140.dll", False), "loads VCRUNTIME140.dll"),
            # A C++ runtime, delay-loaded.
            "delay-loaded": (("MSVCP140.dll", True), "delay-loads MSVCP140.dll"),
            # The same, as an old linker wrote it, by virtual address.
            "by address": (("vcruntime140_1.dll", True, False), "delay-loads vcruntime140_1.dll"),
            "debug runtime": (("ucrtbased.dll", False), "loads ucrtbased.dll"),
        }
        for case, (dll, problem) in cases.items():
            with self.subTest(case):
                binary = self.windows_binary([("KERNEL32.dll", False), dll])
                self.assertEqual(assets.windows_problems(assets.pe_imports(binary)), [problem])
                path = self.root / f"{case}.exe"
                path.write_bytes(binary)
                with self.assertRaisesRegex(ValueError, problem):
                    assets.check_windows(argparse.Namespace(binary=path))

    def test_a_file_that_is_not_a_windows_binary_is_refused(self):
        with self.assertRaisesRegex(ValueError, "not a PE file"):
            assets.pe_imports(b"\x7fELF" + bytes(60))

    def test_a_non_windows_archive_must_hold_an_executable(self):
        binary = self.source / "ck-motor"
        binary.write_text("not executable\n")
        binary.chmod(0o644)
        self.pack("linux-x64")
        with self.assertRaisesRegex(ValueError, "must be a regular executable"):
            self.verify("linux-x64")

    def test_an_archive_must_hold_its_notices_and_nothing_else(self):
        archive = self.built / "ck-motor-linux-x64.zip"
        notices = self.source / "THIRD-PARTY-NOTICES.md"
        notices.write_text("", encoding="utf-8")
        self.build("linux-x64")
        with self.assertRaisesRegex(ValueError, "expected only a nonempty ck-motor and THIRD-PARTY-NOTICES.md"):
            self.verify("linux-x64")
        archive.unlink()
        notices.write_text("# Third-party notices\n", encoding="utf-8")
        self.pack("linux-x64")
        with ZipFile(archive, "a") as zipped:
            zipped.writestr("extra.txt", "extra")
        with self.assertRaisesRegex(ValueError, "expected only"):
            self.verify("linux-x64")
        archive.unlink()
        notices.unlink()
        with self.assertRaises(FileNotFoundError):
            self.pack("linux-x64")


class BuildPaths(unittest.TestCase):
    @staticmethod
    def flags(text):
        header, value = text.splitlines()
        assert header == "[target.some-target]"
        return json.loads(value.removeprefix("rustflags = "))

    def test_the_checkout_and_cargos_folder_are_renamed(self):
        root = scratch_directory(self).resolve() / "checkout"
        # Cargo's folder can lie inside the checkout and may not exist yet.
        home = root / "cargo-home"
        renames = build_paths.folders(root, "/toolchain", {"CARGO_HOME": str(home)})
        written = self.flags(build_paths.config("some-target", renames))
        self.assertIn(f"--remap-path-prefix={root}=/motor", written)
        self.assertTrue(any(flag.endswith("toolchain=/rust") for flag in written), written)
        self.assertEqual(written[-1], f"--remap-path-prefix={home}=/cargo")

    def test_a_windows_folder_is_found_with_either_separator(self):
        renames = {r"C:\Users\builder\.cargo": "/cargo", "C:/Users/builder/.cargo": "/cargo"}
        for text in (rb"x C:\Users\builder\.cargo\registry", b"x c:/users/builder/.cargo/registry"):
            with self.subTest(text=text):
                self.assertEqual(len(build_paths.remaining(text, renames)), 1)
        self.assertEqual(build_paths.remaining(b"/cargo/registry /motor/crates", renames), [])

    def test_only_windows_gets_the_static_runtime(self):
        static = '"-C", "target-feature=+crt-static"'
        self.assertIn(static, build_paths.config("aarch64-pc-windows-msvc", {}))
        self.assertNotIn(static, build_paths.config("aarch64-unknown-linux-musl", {}))

    def test_backslashes_survive_the_configuration(self):
        text = build_paths.config("some-target", {r"C:\Users\builder\.cargo": "/cargo"})
        self.assertEqual(self.flags(text), [r"--remap-path-prefix=C:\Users\builder\.cargo=/cargo"])


class ReleaseBuild(unittest.TestCase):
    """scripts/release/build.sh in a small repository, with a stand-in Cargo
    that writes a program naming the commit it was given."""

    TARGET = "x86_64-unknown-linux-musl"

    def setUp(self):
        base = scratch_directory(self)
        self.root = base / "source"
        self.trace = base / "trace"
        tools = base / "bin"
        tools.mkdir()
        for name in ("build.sh", "build_paths.py"):
            path = self.root / "scripts/release" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes((ROOT / "scripts/release" / name).read_bytes())
        (self.root / "Cargo.lock").write_bytes(b"lock fixture\n")
        (self.root / ".gitignore").write_text("/target/\n__pycache__/\n")
        self.env = {key: value for key, value in os.environ.items() if key != "RELEASE_REVISION"}
        self.env.update(PATH=f"{tools}{os.pathsep}{os.environ['PATH']}", RELEASE_TRACE=str(self.trace),
                        MOTOR_BUILD_COMMIT="stale-caller-value", RUSTFLAGS="-C opt-level=0",
                        CARGO_TARGET_DIR=str(base / "elsewhere"),
                        GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        self.tool(tools / "rustc", "print('/toolchain')\n")
        self.tool(tools / "musl-gcc", "")
        self.tool(tools / "nm", """import os
print('0000000100001234 T _main')
if os.getenv('DEBUG_MAP'):
    print('0000000000000000 - 03 0001   OSO /build/object.o')
if os.getenv('INSPECTION_FAILED'):
    raise SystemExit(1)
""")
        self.tool(tools / "cargo", """import json, os, pathlib, sys
names = ('MOTOR_BUILD_COMMIT', 'CK_BUILD_GIT_SHA', 'CK_BUILD_GIT_STATUS', 'CK_BUILD_LOCK_DIGEST',
         'CC_x86_64_unknown_linux_musl', 'RUSTFLAGS')
pathlib.Path(os.environ['RELEASE_TRACE']).write_text(json.dumps(
    {'args': sys.argv[1:], 'env': {name: os.environ.get(name) for name in names}}))
target = sys.argv[sys.argv.index('--target') + 1]
program = pathlib.Path(os.environ['CARGO_TARGET_DIR']) / target / 'release/ck-motor'
program.parent.mkdir(parents=True, exist_ok=True)
commit = os.environ.get('WRONG_COMMIT') or os.environ['MOTOR_BUILD_COMMIT']
leak = os.getcwd() if os.environ.get('LEAK') else ''
program.write_text(f"#!{sys.executable}\\nprint('0.1.0 ({commit})')\\n# {leak}\\n")
program.chmod(0o755)
""")
        for command in (["init", "-q"], ["config", "user.name", "Release test"],
                        ["config", "user.email", "release-test@localhost"], ["add", "."],
                        ["commit", "-qm", "fixture"]):
            self.git(*command)
        self.commit = self.git("rev-parse", "HEAD").strip()

    @staticmethod
    def tool(path, body):
        path.write_text(f"#!{sys.executable}\n{body}")
        path.chmod(0o755)

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.root, env=self.env, text=True,
                              capture_output=True, check=True).stdout

    def build(self, target=TARGET, **env):
        return subprocess.run(["bash", "scripts/release/build.sh", target], cwd=self.root,
                              env={**self.env, **env}, text=True, capture_output=True)

    def test_cargo_gets_the_build_facts_and_the_static_target(self):
        result = self.build()
        self.assertEqual(result.returncode, 0, result.stderr)
        trace = json.loads(self.trace.read_text())
        self.assertEqual(trace["env"], {
            "MOTOR_BUILD_COMMIT": self.commit,
            "CK_BUILD_GIT_SHA": self.commit,
            "CK_BUILD_GIT_STATUS": "clean",
            "CK_BUILD_LOCK_DIGEST": hashlib.sha256(b"lock fixture\n").hexdigest(),
            "CC_x86_64_unknown_linux_musl": "musl-gcc",
            # Cargo would take these flags instead of the release's own.
            "RUSTFLAGS": None,
        })
        self.assertEqual(trace["args"], ["rustc", "--locked", "--release", "--target", self.TARGET,
                                         "--config", "target/release-build.toml",
                                         "-p", "motor-module", "--bin", "ck-motor", "--"])
        config = tomllib.loads((self.root / "target/release-build.toml").read_text())
        self.assertIn(f"--remap-path-prefix={self.root.resolve()}=/motor",
                      config["target"][self.TARGET]["rustflags"])
        self.assertIn(f"0.1.0 ({self.commit})", result.stdout)
        built = self.root / "target" / self.TARGET / "release"
        self.assertEqual([path.name for path in built.iterdir()], ["ck-motor"])

    def test_cargo_builds_the_intel_macos_client(self):
        target = "x86_64-apple-darwin"
        result = self.build(target)
        self.assertEqual(result.returncode, 0, result.stderr)
        trace = json.loads(self.trace.read_text())
        self.assertEqual(trace["args"], ["rustc", "--locked", "--release", "--target", target,
                                         "--config", "target/release-build.toml",
                                         "-p", "motor-module", "--bin", "ck-motor", "--"])
        self.assertIn(f"0.1.0 ({self.commit})", result.stdout)
        self.assertTrue((self.root / "target" / target / "release/ck-motor").is_file())

    def test_macos_debug_map_inspection_must_finish_and_find_no_entries(self):
        for target in ('aarch64-apple-darwin', 'x86_64-apple-darwin'):
            for flag, reason in [('INSPECTION_FAILED', 'could not inspect'), ('DEBUG_MAP', 'debug-map entries')]:
                with self.subTest(target=target, flag=flag):
                    result = self.build(target, **{flag: '1'})
                    self.assertNotEqual(result.returncode, 0, result.stdout)
                    self.assertIn(reason, result.stderr)

    def test_a_program_that_is_not_this_clean_commit_is_refused(self):
        for case, env, message in (
            ("names another commit", {"WRONG_COMMIT": "b" * 40}, "does not name commit"),
            ("another commit is checked out", {"RELEASE_REVISION": "b" * 40}, "checked out"),
            ("contains a build folder", {"LEAK": "1"}, "contains build folders"),
        ):
            with self.subTest(case):
                result = self.build(**env)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(message, result.stderr)
        self.trace.unlink()
        (self.root / "untracked").touch()
        result = self.build()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changed tree", result.stderr)
        self.assertFalse(self.trace.exists())

    def test_a_target_that_does_not_ship_is_refused(self):
        result = self.build("x86_64-unknown-linux-gnu")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unsupported target", result.stderr)
        self.assertFalse(self.trace.exists())


class ComponentLists(unittest.TestCase):
    def test_the_linux_list_belongs_to_the_pinned_rust(self):
        """Rust links its own musl and unwinder into a static Linux program. A
        new toolchain can bring other versions, so it needs a look at the list."""
        rust = tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
        components = json.loads((ROOT / "licenses/components/linux-musl.json").read_text())
        self.assertEqual(len(components), 2)
        for component in components:
            self.assertIn(f"Rust {rust}'s", component["name"],
                          "check the versions, links and texts of this list for the new Rust, then its names")
            self.assertTrue((ROOT / "licenses" / component["text_file"]).is_file())


if __name__ == "__main__":
    unittest.main()
