#!/usr/bin/env python3
"""Keep the build computer's folder names out of the released program.

Rust stores source paths in a program for its panic messages. They would name
the folders of the computer that built it, and two builds of one commit in
different folders would differ.

    build_paths.py config <rust target>    print the release's Cargo configuration
    build_paths.py check <file>...         refuse a file that still contains one

Run it from the repository's root.
"""

import json
import os
from pathlib import Path
import subprocess
import sys


def short_name(path: str) -> str:
    """Return a Windows path with its short folder names, such as `C:\\Users\\RUNNER~1`.

    Windows keeps them for old programs, and some build tools write them.
    """
    if os.name != "nt":
        return path
    import ctypes

    buffer = ctypes.create_unicode_buffer(32768)
    length = ctypes.windll.kernel32.GetShortPathNameW(path, buffer, len(buffer))
    # 0 means that the folder doesn't exist, so no compiler can have seen it.
    return buffer.value if length else path


def folders(root: Path, sysroot: str, environment: dict[str, str]) -> dict[str, str]:
    """Return each build folder, as given, with links resolved and shortened, and its new name.

    The compiler's own folder appears if its library sources are installed there.
    """
    cargo_home = Path(environment.get("CARGO_HOME") or Path.home() / ".cargo")
    found = {}
    for folder, name in ((root, "/motor"), (cargo_home, "/cargo"), (sysroot, "/rust")):
        given, resolved = os.path.abspath(folder), os.path.realpath(folder)
        for path in (given, resolved, short_name(given), short_name(resolved)):
            # Compilers on Windows write either separator.
            found[path] = name
            found[path.replace("\\", "/")] = name
    return found


def config(target: str, renames: dict[str, str]) -> str:
    # rustc uses the last prefix that matches, so a folder inside another one
    # comes later.
    flags = [f"--remap-path-prefix={folder}={renames[folder]}" for folder in sorted(renames, key=len)]
    if target.endswith("-windows-msvc"):
        # Without it the program needs Microsoft's Visual C++ runtime installed.
        # The C code that `cc` compiles follows this flag.
        flags += ["-C", "target-feature=+crt-static"]
    return f"[target.{target}]\nrustflags = {json.dumps(flags)}\n"


def remaining(contents: bytes, renames: dict[str, str]) -> list[str]:
    """Return the build folders that `contents` still names."""
    lowered = contents.lower()
    return [folder for folder in renames if folder.lower().encode() in lowered]


def main() -> int:
    if len(sys.argv) < 3 or sys.argv[1] not in ("config", "check"):
        print(__doc__, file=sys.stderr)
        return 2
    sysroot = subprocess.run(["rustc", "--print", "sysroot"], check=True, capture_output=True, text=True)
    renames = folders(Path(), sysroot.stdout.strip(), dict(os.environ))
    if sys.argv[1] == "config":
        print(config(sys.argv[2], renames), end="")
        return 0
    refused = 0
    for name in sys.argv[2:]:
        left = remaining(Path(name).read_bytes(), renames)
        if left:
            print(f"REFUSING: {name} contains build folders: {', '.join(left)}", file=sys.stderr)
            refused = 1
        else:
            print(f"no build folder in {name}")
    return refused


if __name__ == "__main__":
    raise SystemExit(main())
