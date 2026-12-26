# Linux job image

`build.py` builds a shared, immutable **tool image**, not a tenant disk. It uses
the JSON document `versions.txt`; it never discovers versions from the operator
host during a build. Rebuilding the inputs under another version name is
supported; byte-identical filesystem images are not promised.

## Inputs

`script/runner/toolchain.json` is the job-visible toolchain contract for the
build server, Boat and tenant images. The tenant recipe calls Boat's tool
installer with the tenant role, including the separate frozen `stable` copy,
exact Rust components/targets, upstream NATS, GNU aliases and pinned runtime
archives. The legacy release fields in `versions.txt` are still validated
(including its pnpm 11.1.2 constraint), but do not select installed tools.
`capture-versions.py` only refreshes that legacy summary. To propose a
toolchain refresh, capture on the
tool-supplying Linux server and review the shared manifest:

```sh
python3 script/runner/toolchain-parity.py --capture > toolchain-state.json
python3 script/runner/toolchain-parity.py --from-capture toolchain-state.json \
  > toolchain-proposed.json
```

Review the proposed shared manifest, source archives and per-role differences,
then refresh both images' `runner_inputs_sha256` maps. Tenant pins also cover
the shared Boat installer, parity checker, account installer and inotify sysctl.
There is no automatic capture in the build path.

The other inputs are:

- Linux 6.18.58 with a recorded kernel.org SHA-256, built with GCC 13.4.0.
  Descriptor-relative cleanup requires `fchmodat2(AT_EMPTY_PATH)`, introduced
  in Linux 6.6; the 6.1 series cannot provide it through a config change. The
  minimum is 6.18 to stay on a [Firecracker-supported guest kernel series](https://github.com/firecracker-microvm/firecracker/blob/v1.17.0/docs/kernel-policy.md)
  with that syscall; 6.12 is not a supported series.
  `kernel-options.txt` requests built-in XFS (including reflink), overlayfs,
  ext4, virtio block/network/vsock and the systemd job-isolation prerequisites.
  The resolved configuration, not just the requested options, is checked.
  All nftables inet reject variants and IPv4/IPv6 reject helpers are required
  built-in: defconfig otherwise leaves reject expressions modular, which cannot
  work with the locked, module-store-free guest. Counter, metadata, payload and
  interval-set expressions are part of `NF_TABLES` itself in Linux 6.18; there is
  no separate `NFT_COUNTER` option at this pin.
  CPU entropy is trusted by default in 6.18; the old `RANDOM_TRUST_CPU` config
  option no longer exists.
  The boot drivers are compared with Firecracker 1.17's
  [validated x86-64 6.18 config](https://github.com/firecracker-microvm/firecracker/blob/v1.17.0/resources/guest_configs/microvm-kernel-ci-x86_64-6.18.config).
  `HW_RANDOM` and `HW_RANDOM_VIRTIO` are built in for virtio-rng; `PRINTK`
  preserves boot/panic logs on the 8250 `ttyS0` console. The selected
  `VIRTIO_VSOCKETS_COMMON` transport is checked explicitly. Unlike the ACPI
  validation config, this guest keeps `VIRTIO_MMIO_CMDLINE_DEVICES=y` for its
  existing legacy MMIO boot path. The validation config targets Amazon Linux,
  so its unrelated settings do not replace this image's firewall and isolation
  requirements.
- Debian trixie from the dated Debian snapshot in `versions.txt`. Packages,
  including Python 3, C/clang/lld, SQLite, mingw win32 and hivex, are resolved
  from that signed snapshot. Systemd must be at least 257 for `PrivatePIDs`.
  Node/npm come from the pinned upstream distribution rather than the
  distribution's Node package.
- SHA-256-pinned copies of the runner's `tools.txt`, `install-tools.sh`,
  `build-sccache.sh` and `motor-net.nft`. A changed source
  file fails the build until its pin is deliberately updated. Every Cargo tool
  is installed by the existing installer, which uses locked release versions
  or full Git revisions. `build-sccache.sh` installs the stock crates.io
  release pinned in `script/runner/toolchain.json`.
- Git built from the build server's release (`toolchain.json`'s `tools.git`:
  kernel.org source with a pinned SHA-256) by the pinned `build-git.sh`, into
  `/usr/local/lib/git/<version>` and linked from `/usr/local/bin`, ahead of
  Debian's older git on the agent's and jobs' PATH. Debian's git package stays
  installed; the build dependencies (libcurl GnuTLS, expat, PCRE2, zlib,
  gettext) are in the package list. Image verification runs the git the agent's
  PATH finds and requires the server's exact `git --version`.
- Binaryen 120 comes from the official upstream x86_64 Linux release archive,
  pinned by SHA-256 in `toolchain.json` and installed under
  `/usr/local/lib/binaryen/120`; the distro `binaryen` package is purged. The
  agent PATH resolves `/usr/local/bin/wasm-opt` to that release and image
  verification requires major version 120, matching the build server.
- OpenJDK 21 from the Debian snapshot, and Google's Android SDK packages,
  pinned by URL and SHA-256 in `toolchain.json` (`tools.android-sdk`) and
  unpacked by `script/runner/android-sdk.py` into
  `/usr/local/lib/motor/android-sdk`. The unpacked SDK takes about 2.9 GiB, the
  JDK 0.3 GiB and the three Android Rust targets 0.4 GiB. Only this image
  contains them, not Boat's. Image verification runs the tools and links C and
  Rust libraries for all three ABIs as `motor-job`, in a root that holds only
  the system paths a job sees.
- An explicitly supplied Linux `motor-runner` binary. Its SHA-256 is recorded
  in the manifest. Use a binary built from the intended reviewed Motor commit
  and record that commit in the operator's release record. The build executes
  the binary inside the guest chroot, so an incompatible libc/architecture
  fails rather than producing a silently unusable image. A static musl binary
  avoids depending on the build host's libc. Parse-only refusal probes require
  `tenant-agent` and `--tenant-vm` without starting either service.

Rustup, Node and Bun downloads are checked against their published SHA-256s
over HTTPS. Rustup checks the pinned toolchain downloads. npm installs exact
npm/pnpm versions with lifecycle scripts disabled. A reachable public registry,
the public pinned Git tools and the historical Debian snapshot are necessary
for a full build. No credentials or adjacent checkout are inputs.

## Operator build

Full image builds require root on a **dedicated Linux x86_64 operator host**;
do not run them through the unprivileged remote-job lane. First install and
activate the [root-trusted VM storage mount](../../docs/linux-microvm.md#install).
The default output root is `/var/lib/motor-vm/tenant-images`; do not use the
`/srv/build/vm` source spelling for root-run operations. The host needs
debootstrap with trixie support and current Debian archive signing keys,
e2fsprogs, util-linux, Python 3, curl, xz, make, GCC 13.4.0 (`gcc-13`), flex,
bison, bc, libssl-dev and libelf-dev. The build requires either an explicit
first-build allocated-byte cap (`--build-budget-gib`) or a matching successful
`disk-usage.json` (`--peak-profile`); there is no implicit scratch estimate.
The free-space floor is 170 GiB. A first 64 GiB cap therefore needs 234 GiB free,
not because the build is known to need 64 GiB, but because that is the operator's
admitted limit until a peak is measured. Cargo invocations within this build
are serial; `--jobs` caps each build's parallelism. Both Rust compiler-wrapper
environment variables are explicitly cleared, including in the chroot.

Build the static `motor-runner` on a Linux x86_64 build server before passing it
to the image builder. Install the operator-only `musl-tools` apt package and the
Rust musl target. The runner's `ring` dependency compiles C code: set
`CC_x86_64_unknown_linux_musl=musl-gcc` explicitly because the default
`x86_64-linux-musl-gcc` executable is not provided by `musl-tools`.

```sh
sudo apt-get install -y musl-tools
rustup target add x86_64-unknown-linux-musl
command -v musl-gcc >/dev/null || { echo 'musl-gcc is required; install musl-tools' >&2; exit 1; }
env -u GIT_CONFIG_COUNT -u GIT_CONFIG_KEY_0 -u GIT_CONFIG_VALUE_0 \
  CC_x86_64_unknown_linux_musl=musl-gcc \
  MOTOR_BUILD_COMMIT="$(git rev-parse HEAD)" \
  cargo build --release --locked --target x86_64-unknown-linux-musl -p motor-runner
```

```sh
sudo python3 script/tenant-image/build.py build EXAMPLE_VERSION \
  --runner "$PWD/target/x86_64-unknown-linux-musl/release/motor-runner" \
  --jobs 4 --build-budget-gib 64
python3 script/tenant-image/build.py inventory \
  /var/lib/motor-vm/tenant-images/EXAMPLE_VERSION
```

The build logs checkpoints and writes `disk-usage.json` beside its artifacts on
both success and ordinary failure, with periodic sampled peaks of allocated
file blocks owned by this version (nominal one-second interval plus phase
checkpoints). Sparse holes are not counted as 32 GiB of
real use, hardlinks are deduplicated, symlinks/mounts are not traversed, and
reflink sharing can conservatively overcount blocks. The minimum global free
space is reported separately: activity by other jobs cannot masquerade as the
build's allocated-byte peak. An in-progress profile is refreshed during the build
but cannot admit another build. A complete successful matching profile admits
its peak plus 25%, rounded up to GiB, plus 4 GiB; recipe, runner, input pins and
job count must match. For example, a repeat build can replace the explicit cap
with `--peak-profile /var/lib/motor-vm/tenant-images/PRIOR_VERSION/disk-usage.json`.
The monitor stops only its active build process group on cap/floor/measurement
failure and retains the failed version; SIGKILL or host loss can leave only the
last in-progress sample, never a reusable successful profile.

The version directory is reserved with an exclusive `mkdir` **before** checking
the binary, downloading or building anything. Even a concurrent invocation
cannot overwrite a version. A failed build deliberately leaves its reserved
directory and `.work` for diagnosis; `build.py inventory` rejects any directory
that still contains `.work`. Before manually
removing a failed version to retry, check that no mounts remain under `.work`.
Never recursively delete a chroot with live bind mounts. The rootfs subprocess
runs in a private mount namespace, with its /dev subtree private too. Cleanup
parses that namespace's mountinfo and identifies stage descendants by directory
`(st_dev, st_ino)` ancestry (including the same directory through another bind
alias), not by a mountpoint pathname prefix. It performs blocking, non-lazy
unmounts deepest first, including nested or stacked mounts. It refuses
busy/unchanged mounts by name. The parent checks its own mountinfo before artifact promotion and again
immediately before stage removal; a failed fence retains staging and publishes
no manifest. Successful builders remove scratch, then write `manifest.json` as
their completion record. `python3 build.py check-mounts RETAINED_VERSION` is the
read-only mount fence to run before any manual disposal of an incomplete
version. Existing completed versions must never be removed to rebuild in place.

The build creates the following artifacts under the operator-host output root,
`/var/lib/motor-vm/tenant-images/<version>/`, where `<version>` is the chosen release name:

- `vmlinux`, `rootfs`: read-only files; rootfs is an ext4 **lower**, not the
  tenant's XFS data filesystem;
- `manifest.json`: version, exact parsed `versions.txt`, kernel/rootfs/runner
  SHA-256s, and the required kernel boot arguments;
- `versions.txt`, `kernel.config`, `packages.txt`, `tools.json`: input pins,
  resolved kernel options, installed package versions and executed tool probes.

Each build also writes `kernel`, `rootfs.ext4`, `toolchain.ext4` and
`manifest.json` under `/var/lib/motor-vm/job-image-staging/<generation>`.
`--job-generation` defaults to the version for helper-compatible names:
1–128 ASCII letters, digits, `_` or `-`, excluding `pins` and `locks`.
Versions containing dots require an explicit generation. With `--output-root`,
the staging root is `job-image-staging` beside the chosen tenant output root.
The job root omits `/usr/local`; job-only init mounts the immutable pmem
toolchain with `ro,dax=always` and binds `/usr/local` read-only before starting
systemd. Tenant outputs are packed first and are not modified by the split.
The toolchain includes empty Cargo `registry` and `git` directories; it seeds
no crate sources. The helper supplies runner arguments on each VM's boot line,
not in either image.

The image contains systemd, `motor-job`/`motor-cache`/`motor-setup` nologin accounts, sudo/ACL
and namespace prerequisites, Python 3 and `motor-runner`. The existing tools
installer's build-only directories live inside the disposable chroot; only
`/usr/local/lib/motor/cargo/bin`, `/usr/local/lib/motor/rustup`, the parity
checker/manifest and sccache build receipts enter the image. Bun lives at
`/usr/local/lib/motor/bun/bin` (the manifest's `tools.bun.path_by_role.tenant`),
The job VM installs its tools under root-owned paths, not under `/home`. The recipe
removes `/home/ubuntu` after moving the Rust toolchain out and refuses the image
if anything remains under `/home` or `/Users`. Required packages and Git build
dependencies come from the shared manifest in addition to the tenant OS packages.
Both images create `motor-job` with the manifest's exact UID and primary GID;
numeric collisions refuse the build and name the existing owner. `motor-cache`
remains an image-local, non-job account with a system-assigned identity. So
does `motor-setup`, as which the runner installs a project's JavaScript packages
before its job. It shares no group with the runner or the job, and the build and
the check inside the booted guest refuse one that does.
Registry, Git, build and compile caches are not baked into the shared image.
Firecracker/jailer and the kernel compiler are host-only prerequisites from
`tools.txt`, not guest VM-launching tools.

## Job VM boot

The runner starts in the guest with one job and one workspace. The host passes
its attach settings over vsock. See [Linux microVM components](../../docs/linux-microvm.md).

## Checks

Portable checks (no root, no VM, no network):

```sh
python3 -W error script/tenant-image/test_tenant_image.py
python3 -W error script/tenant-image/test_job_images.py
python3 -W error script/tenant-image/test_build_storage.py
bash -n script/tenant-image/build-kernel.sh script/tenant-image/build-rootfs.sh
sh -n script/tenant-image/guest/motor-init
```

Resolve the actual pinned kernel configuration without compiling a kernel
(unprivileged Linux, network, compiler prerequisites; output must not exist):

```sh
python3 script/tenant-image/build.py kernel-config /absolute/scratch/kernel-config
```

Toolchain parity runs `script/runner/syscall-surface.py`'s direct-syscall probes
in every role, on the host and in jobs. To check only the syscall contract in
a real job (with reflink-capable `TMPDIR`), run:

```sh
python3 script/runner/syscall-surface.py --check --job
```

The probe must reject an old 6.1 tenant kernel at `fchmodat2.EMPTY_PATH` and
pass after rebuilding and qualifying a new image version. In `--job` mode,
the probe expects `ENOSYS` for `clone3` in every role because PID-init's seccomp
policy deliberately denies it. Outside job mode, the invalid call must reach
the kernel and return `EINVAL`.

The portable tests cover immutable-version refusal through the real CLI,
repeat builds into different names, real artifact hashing, pin drift, failed
build reservations, actual resolved-config rejection, capability-probe error
handling and the agent's environment. Fake artifacts in these tests are **not**
evidence of a built or booted production image. Invoke these tests directly;
the central script-test registry is outside this directory's edit scope.

On the dedicated VM host, first run artifact `inventory`. To qualify a real
boot, add `systemd.wants=motor-image-check.service` to the manifest boot args
and capture its console result. That opt-in service verifies systemd PID 1,
the writable overlay, read-only ext4 lower, exact 1 GiB tmpfs limit, accounts,
active agent/rules, loaded `motor_net`, private writes and denied lower writes.
It is not enabled on normal boots. After tenant attachment, an operator can
also run `/usr/local/libexec/hosted_image_check.py` inside the guest
to probe XFS FICLONE between `/tenant/state` and both bound workspace roots.
These live-guest checks require the dedicated operator host and must not be
counted as passing when skipped.

## Rebuilding guest boot policy

A kernel-feature, module-load policy or guest-unit change requires a **new image
version**, using the normal `build.py build NEW_VERSION --runner ...` path. Do
not replace only the kernel or edit an existing completed rootfs in place: that
would retain old guest-unit/module configuration and break the manifest's artifact
hashes. Reuse the original verified runner binary when no runner code change is
intended; the builder executes it inside the newly built userland as before.
Set an explicit allocated-build-byte cap for the first rebuild, or supply a
successful peak profile matching the recipe, runner, input pins and job count.
After the build completes, `build.py inventory NEW_IMAGE` must verify artifact
hashes and kernel requirements. Run the operator check below on the rebuilt
image before deploying it.

## Operator qualification

Publish the staged generation and run a real Linux job through `motor-host`.
The [real job VM sandbox lane](../../docs/linux-microvm.md#tests) checks the
booted guest, mounted checkout, path mapping and process isolation. A fixture
that only builds or inventories an image does not prove guest isolation.
