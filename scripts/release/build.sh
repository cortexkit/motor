#!/usr/bin/env bash
# Builds the release ck-motor for one Rust target from a clean checkout, and
# checks that the program names the commit it was built from. The release
# workflow runs it on each target's own runner.
#
# scripts/build-ck-motor-card.sh passes the same build facts, but it builds for
# the computer it runs on, which on Linux means a program tied to that
# computer's glibc, and it leaves the build folders in the program.
#
# Usage: scripts/release/build.sh <rust target>
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."

die() { printf 'release build: %s\n' "$*" >&2; exit 1; }

target="${1:?usage: $0 <rust target>}"
suffix=""
case "$target" in
  aarch64-apple-darwin | x86_64-apple-darwin) ;;
  x86_64-unknown-linux-musl | aarch64-unknown-linux-musl)
    # Rust brings its own musl for linking. The C code in the dependencies has
    # to be compiled against musl's headers too, never against glibc's.
    command -v musl-gcc >/dev/null || die "musl-gcc is required; install musl-tools"
    export "CC_${target//-/_}=musl-gcc"
    ;;
  x86_64-pc-windows-msvc | aarch64-pc-windows-msvc)
    suffix=.exe
    # AWS-LC assembles its x86-64 code with NASM, which a Windows runner may not
    # have. Its package holds the assembled files for that case, but uses them
    # only when allowed to. It ignores this on ARM.
    export AWS_LC_SYS_PREBUILT_NASM=1
    ;;
  *) die "unsupported target: $target" ;;
esac

commit=$(git rev-parse HEAD)
[[ "$commit" == "${RELEASE_REVISION:-$commit}" ]] || die "expected $RELEASE_REVISION, checked out $commit"
# A changed tree's bytes would not be the commit the program claims. Untracked
# files count too, since a release runner's checkout has none.
clean() { [[ -z "$(git status --porcelain --untracked-files=all)" ]]; }
clean || die "refusing to build a changed tree as $commit"

python=python3
[[ -z "$suffix" ]] || python=python

export MOTOR_BUILD_COMMIT="$commit"
export CK_BUILD_GIT_SHA="$commit"
export CK_BUILD_GIT_STATUS=clean
CK_BUILD_LOCK_DIGEST=$("$python" -c 'import hashlib, pathlib; print(hashlib.sha256(pathlib.Path("Cargo.lock").read_bytes()).hexdigest())')
export CK_BUILD_LOCK_DIGEST

# Cargo ignores the flags in the configuration file if one of these is set.
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
export CARGO_TARGET_DIR=target
mkdir -p target
"$python" scripts/release/build_paths.py config "$target" > target/release-build.toml
cat target/release-build.toml

# rustc's flags don't reach C code. AWS-LC keeps its folder out of its own C
# code, except on Windows. A leading slash would be rewritten by Git Bash.
case "$target" in
  x86_64-pc-windows-msvc) export CFLAGS="-d1trimfile:${CARGO_HOME:?}" ;;
  # On ARM, both clang-cl and clang compile C code, and share only this spelling.
  aarch64-pc-windows-msvc) export CFLAGS="-Xclang -fmacro-prefix-map=${CARGO_HOME:?}=" ;;
esac

# Name, version and icon that Windows shows for the program. The package is made
# for a build script, which this repository doesn't allow (scripts/no-build-scripts.py),
# so its example writes the object file here.
link=()
if [[ -n "$suffix" ]]; then
  cargo install cortexkit-windows-program-info --version =0.1.2 --locked \
    --example object --root target/program-info
  package=$(cargo pkgid -p motor-module)
  target/program-info/bin/object ck-motor "Remote Builds" "${package##*[#@]}" "${target%%-*}" \
    target/program-info/ck-motor.obj
  link=(-C "link-arg=$(cygpath -am target/program-info/ck-motor.obj)")
fi

echo "building ck-motor for $target at $commit"
cargo rustc --locked --release --target "$target" --config target/release-build.toml \
  -p motor-module --bin ck-motor -- ${link[@]+"${link[@]}"}
if [[ "$(git rev-parse HEAD)" != "$commit" ]] || ! clean; then
  die "the checkout changed during the build"
fi

built="target/$target/release/ck-motor$suffix"
# The `ck-` names are kept for installed programs, so the same bytes run under a
# `ckdev-` name.
probe="target/$target/release/ckdev-motor$suffix"
cp "$built" "$probe"
version=$("$probe" --version) || die "the built program does not run"
rm -f "$probe"
[[ "$version" == *"($commit)" ]] || die "ck-motor does not name commit $commit: $version"
echo "ck-motor --version: $version"

if [[ -n "$suffix" ]]; then
  shown=$(powershell -NoProfile -Command "(Get-Item '$built').VersionInfo.FileDescription" | tr -d '\r')
  [[ "$shown" == "Remote Builds" ]] || die "Windows shows '$shown' as the program's name"
fi

"$python" scripts/release/build_paths.py check "$built"
# A Mach-O debug map names object files on the build computer. Cargo can finish
# even when stripping it failed, so look for it.
if [[ "$target" == *-apple-darwin ]]; then
  # Count through EOF. With pipefail, even a partial listing from a failed
  # inspection stops packaging instead of looking like zero matches.
  entries=$(nm -a "$built" | awk '/ OSO / { count++ } END { print count+0 }') || die "could not inspect the macOS debug map"
  [[ "$entries" == 0 ]] || die "ck-motor still carries $entries debug-map entries"
fi
