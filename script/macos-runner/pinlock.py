"""Reviewed macOS pins and candidate measurements. A candidate is not a release."""

import argparse
import copy
import json
from pathlib import Path
import re

import parity

HERE = Path(__file__).resolve().parent
PENDING = "pending measurement"
# The image builds this revision, not the current checkout. Its agent must set
# the build-volume cache paths required by rebuild_environment().
AGENT_COMMIT = "9298bd384aa1b8aea1703ad33efd4aaa1d963974"


def seed(server):
    chains = parity.rust_toolchains(server, rebuild=True, include_rune=True, include_intel=True)
    for spec in chains.values():
        spec.update(rustc_verbose=PENDING, sha256=PENDING)
    bins = {name: copy.deepcopy(spec) for name, spec in server["cargo_binaries"].items()
            if not name.startswith("sccache")}
    for spec in bins.values():
        if not spec.get("proxy"):
            spec["sha256"] = PENDING
    installs = [copy.deepcopy(spec) for spec in server["cargo_installs"] if spec["crate"] != "sccache"]
    for spec in installs:
        if "git" in spec:
            spec["source"] = {"url": spec["git"] + "/archive/" + spec["rev"] + ".tar.gz", "sha256": PENDING}
    return {
        "schema": 1, "platform": "macos", "release_status": "pending review",
        "ipsw": {"version": "27.2", "build": "26B123", "file": "macos-27.2-26B123.ipsw",
                 "size": 25595669503,
                 "sha256": "6613b34e8589db2202a01ec37a2648afb141ece13428175183f8f3e38438534f"},
        "observed_host": {"version": "27.2", "build": "26B123"},
        "clt": {"package_id": "com.apple.pkg.CLTools_Executables", "version": PENDING,
                "softwareupdate_label": PENDING},
        "rustup": server["rustup"], "rust_profile": server["rust_profile"],
        "rust_default": server["rust_default"].replace("x86_64-unknown-linux-gnu", parity.HOST),
        "rust_toolchains": chains, "stable_copy_from": "1.99.0-" + parity.HOST,
        "cargo_home": "/opt/motor/cargo", "rustup_home": "/opt/motor/rustup",
        "cargo_binaries": bins,
        "cargo_installs": installs,
        "sources": {
            "rustup": {"url": f"https://static.rust-lang.org/rustup/archive/{server['rustup']}/{parity.HOST}/rustup-init", "sha256": PENDING},
            "bun": {"url": f"https://github.com/oven-sh/bun/releases/download/bun-v{server['tools']['bun']['version']}/bun-darwin-aarch64.zip", "sha256": PENDING},
            "git": {"url": server["tools"]["git"]["source"]["url"], "sha256": server["tools"]["git"]["source"]["sha256"]},
            "bash": {"version": "5.2.37", "url": "https://ftp.gnu.org/gnu/bash/bash-5.2.37.tar.gz",
                     "sha256": "9599b22ecd1d5787ad7d3b7bf0c59f312b3396d1e281175dd1f8a4014da621ff"},
            "cmake": copy.deepcopy(parity.CMAKE_SOURCE),
            "go": copy.deepcopy(parity.GO_SOURCE),
        },
        "tools": {
            "bun": {"path": "/opt/motor/bun/bin/bun", "version": server["tools"]["bun"]["version"], "sha256": PENDING},
            "git": {"path": "/opt/motor/bin/git", "version": server["tools"]["git"]["version"], "sha256": PENDING},
            "bash": {"path": "/opt/motor/bin/bash", "version": PENDING, "sha256": PENDING},
            "cmake": {"path": "/opt/motor/bin/cmake", "version": parity.CMAKE_VERSION, "sha256": PENDING},
            "go": {"path": "/opt/motor/bin/go", "version": parity.GO_VERSION, "sha256": PENDING},
            "gofmt": {"path": "/opt/motor/bin/gofmt", "sha256": PENDING},
        },
        "agent": {"commit": AGENT_COMMIT, "sha256": PENDING},
        "prep_tools": {name: {"path": "bin/" + name, "sha256": PENDING} for name in ("cargo", "rustc", "bun", "git")},
        "job_environment_by_role": {"macos": copy.deepcopy(parity.rebuild_environment())},
    }


def pending(value, path=""):
    if isinstance(value, dict):
        return [item for key, child in value.items() for item in pending(child, path + "." + key)]
    if isinstance(value, list):
        return [item for index, child in enumerate(value) for item in pending(child, path + f"[{index}] ")]
    return [path] if value == PENDING else []


def require_ready(manifest, *, require_rebuild=False):
    missing = pending(manifest)
    if missing or manifest.get("release_status") != "reviewed":
        raise ValueError("macOS pin lock is not reviewed; measure, review and commit the candidate first: " + ", ".join(missing))
    if not re.fullmatch(r"[a-f0-9]{40}", manifest["agent"]["commit"]):
        raise ValueError("agent needs a full pinned source commit")
    for source in [*manifest["sources"].values(), *(row["source"] for row in manifest["cargo_installs"] if "git" in row)]:
        if not parity.sha256(source.get("sha256")):
            raise ValueError("invalid source SHA-256")
    if parity.validate_rebuild_pins(manifest, required=require_rebuild):
        for name in parity.GO_TOOLS:
            if not parity.sha256(manifest["tools"][name].get("sha256")):
                raise ValueError("missing measured Go tool SHA-256: " + name)
    for row in [manifest["ipsw"], manifest["agent"], *manifest["prep_tools"].values()]:
        if not parity.sha256(row.get("sha256")):
            raise ValueError("invalid artifact SHA-256")
    for name, row in manifest["prep_tools"].items():
        if row["path"] != "bin/" + name or name not in ("cargo", "rustc", "bun", "git"):
            raise ValueError("invalid standalone prep tool path")
    if set(manifest["prep_tools"]) != {"cargo", "rustc", "bun", "git"}:
        raise ValueError("missing standalone prep tool")


def candidate(manifest, actual, sources, agent_sha256, prep_tools):
    # Measurement supplies hashes, not permission to replace a requested version
    # or to silently omit an installed toolchain, component or target.
    if set(actual["rust_toolchains"]) != set(manifest["rust_toolchains"]):
        raise ValueError("measured Rust toolchain names differ")
    for name, spec in manifest["rust_toolchains"].items():
        for key in ("rustc", "targets", "components", *(["cargo"] if "cargo" in spec else [])):
            if actual["rust_toolchains"][name].get(key) != spec[key]:
                raise ValueError("measured Rust " + key + " differs: " + name)
    for name, spec in manifest["tools"].items():
        row = actual["tools"].get(name) or {}
        for key in ("path", "version"):
            if spec.get(key) != PENDING and row.get(key) != spec.get(key):
                raise ValueError("measured tool " + key + " differs: " + name)
        if name in parity.GO_TOOLS and row.get("symlink") != "../go/bin/" + name:
            raise ValueError("measured Go tool symlink differs: " + name)
    result = copy.deepcopy(manifest)
    result["release_status"] = "pending review"
    result["rust_toolchains"] = actual["rust_toolchains"]
    result["clt"]["version"] = actual["clt"]
    for name, row in result["cargo_binaries"].items():
        if not row.get("proxy"):
            row["sha256"] = actual["cargo_binaries"][name]["sha256"]
    for name in result["tools"]:
        result["tools"][name].update({key: value for key, value in actual["tools"][name].items()
                                      if key != "symlink"})
    for name, value in sources.items():
        result["sources"][name]["sha256"] = value
    result["agent"]["sha256"] = agent_sha256
    for name, value in prep_tools.items():
        result["prep_tools"][name]["sha256"] = value
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seed", action="store_true", required=True)
    args = parser.parse_args()
    print(json.dumps(seed(json.loads((HERE.parent / "runner/toolchain.json").read_text())), indent=2) + "\n", end="")
