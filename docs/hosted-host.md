# Provision a hosted host

Remote Builds asks the broker for a lease and connects over TLS to `motor-host`
on the registered host the broker selects. For macOS and Windows jobs, the host
agent uses [local-runner mode](#local-runner-mode). The Linux provisioning
procedure in this guide instead installs the root `motor-vm-helper`, the
unprivileged `motor-host` agent, their configs and keys, and a tenant VM for an
account. It exposes one public TLS port and needs no SSH runner. Each installer
prints enrollment data for the broker operator.

## Local-runner mode

In `mode: "local_runner"`, `motor-host` authenticates broker leases and relays
jobs to a `motor-runner` on the same machine. The runner owns the VM lifecycle;
`motor-host` does not use a VM helper or tenant bindings. The required
`local_runner` object needs every setting below with no defaults, except
`report_reservation`, which defaults to `false`:

| Setting | Meaning |
| --- | --- |
| `platform` | `macos-arm64`, `windows-x64`, or `linux-x64`. It must match the host OS and architecture and the broker registration. Windows supports only local-runner mode. |
| `accounts` | Non-empty list of broker subjects of the form `acct:<ULID>` or `org:<ULID>`. Use the same allowlist at the broker and on the host. The host checks the lease subject for an exact match on both Run and Attach. |
| `job_channel`, `event_channel`, `admin_channel` | Paths to the runner's jobs, events, and admin channels: Unix sockets on macOS, named pipes on Windows. The installers set these to match the runner's `--vm-tenant-channels` and configure `--vm-tenant-host` for the host agent's identity. |
| `report_reservation` | Defaults to `false`; set it to `true` only after the broker accepts `reservation_active` and `reservation_until_ms`, and set it back to `false` before rolling back to a broker that does not. Deploy the broker before a host that sends `reservation_until_ms`. |

The host samples the runner's admin `status` with a five-second deadline. Each
available slot contributes one VM's vCPUs and memory to the heartbeat's
`free_vcpus` and `free_mem_mib`. The heartbeat includes runner drain state,
the finish-by time (`accept_until_ms`) of a waiting hold, a reported
reservation's end (`reservation_until_ms`), and attributable warm
workspace hashes. A granted hold alone leaves the host healthy with zero free
capacity. A timeout, error, or incomplete or inconsistent status makes the host
advertise `healthy: false` and zero free capacity instead of reusing stale data.

The agent limits advertised capacity and new Run admissions to the runner's slot
count. It counts jobs that have been admitted but haven't reached the runner yet.

On macOS and Windows, the runner reports metrics under its monitor ID;
`motor-host` sends heartbeats but does not sample or push host metrics.

For installer inputs and service setup, see [Installing the runner](runner-install.md#macos-and-windows-hosts).

## Linux tenant provisioning

The provisioning procedure below is for tenant mode, which is the default.
`motor-host` also implements opt-in `mode: "per_job"` scheduling. The image recipe
does not yet produce the job `rootfs.ext4`/`toolchain.ext4`, and no production path
writes the guest's `/run/motor/runner-args`, so it is not ready for an end-to-end
operator switch.

The host id and the tenant's broker subject (`acct:<ULID>`) are installer
arguments. They are not in this public repository; after installing they live
only in the server's `/etc/motor-host/host.json` and
`/etc/motor-host/provision/tenant-1.json`. Below, `<host-id>` and
`<tenant-sub>` stand for them.

Everything here runs **on the server**, as `ubuntu` with `sudo`, from the
checkout at `/srv/build/src/motor` (cloned directly on a fresh host, or maintained
by `script/runner/sync.sh` on the build server).

## Fresh host preparation

Use a dedicated Ubuntu x86_64 host with KVM, cgroup v2 and systemd 254 or newer.
These steps prepare the same installer and provisioner used below; do not run
`script/runner/setup.sh` to create an unused SSH runner. That script assumes an
XFS array already mounted at `/srv/build`, local operator Rust/Bun/nextest, and
SSH-runner workspaces, tool caches, account pools and network policy. Hosted
jobs get their tools and isolation from the tenant image instead.

1. Install host and image-builder prerequisites, then clone public main as the
   unprivileged build account:

   ```sh
   sudo apt-get update
   sudo apt-get install -y git build-essential musl-tools pkg-config libssl-dev \
     curl ca-certificates python3 binutils ufw xfsprogs util-linux iproute2 \
     nftables acl rsync jq zstd xz-utils debootstrap debian-archive-keyring \
     e2fsprogs gcc-13 flex bison bc libelf-dev
   sudo install -d -o ubuntu -g ubuntu /srv/build/src /srv/build/target
   git clone https://github.com/cortexkit/motor /srv/build/src/motor
   cd /srv/build/src/motor
   git rev-parse HEAD
   ```

   Set the host's inbound policy to SSH only before installing. If UFW is not
   already active, allow SSH before enabling it; never reset existing rules:

   ```sh
   sudo ufw default deny incoming
   sudo ufw default allow outgoing
   sudo ufw allow 22/tcp
   sudo ufw --force enable
   sudo python3 script/runner/inbound_policy.py
   ```

2. Prepare an XFS filesystem with reflinks on the operator-selected data disk,
   persist its UUID mount in `/etc/fstab`, and mount it at `/srv/build/vm`.
   Formatting is destructive: verify the disk is unused first. A dedicated
   tenant-only host need not move the checkout or target directory off the root
   disk. Install and activate the private storage view using
   [linux-microvm.md](linux-microvm.md#install), stopping before its helper-start
   command. The source directory `/srv/build/vm` must be root-owned, mode 0755;
   root-run image and VM operations use only `/var/lib/motor-vm`.

3. Install the pinned Rustup and toolchains from `script/runner/toolchain.json`
   as `ubuntu`. Reuse the image installer's exact-toolchain routine (including
   its independent frozen `stable`, not today's moving channel):

   ```sh
   cd /srv/build/src/motor
   rustup_version=$(python3 -c 'import json; print(json.load(open("script/runner/toolchain.json"))["rustup"])')
   curl -fL "https://static.rust-lang.org/rustup/archive/$rustup_version/x86_64-unknown-linux-gnu/rustup-init" -o /srv/build/src/rustup-init
   curl -fL "https://static.rust-lang.org/rustup/archive/$rustup_version/x86_64-unknown-linux-gnu/rustup-init.sha256" -o /srv/build/src/rustup-init.sha256
   (cd /srv/build/src && sha256sum -c rustup-init.sha256)
   chmod 755 /srv/build/src/rustup-init
   export PATH="$HOME/.cargo/bin:$PATH"
   python3 - <<'PY'
   import importlib.util, json
   from pathlib import Path
   spec = importlib.util.spec_from_file_location("boat_install", "script/boat-image/install.py")
   installer = importlib.util.module_from_spec(spec)
   spec.loader.exec_module(installer)
   installer.install_rust(json.load(open("script/runner/toolchain.json")), Path("/srv/build/src/rustup-init"))
   PY
   ```

   This routine removes unlisted toolchains/components: use it only on a fresh,
   dedicated account. It installs the musl target as well. No runner.env,
   shared sccache or compiler supervisor is required to build the host binaries;
   `install.sh --build` falls back to the checkout owner's `$HOME/.cargo/env`.

4. Install the official Firecracker/jailer release, checking the pinned archive
   hash before extraction:

   ```sh
   cd /srv/build/src
   curl -fL https://github.com/firecracker-microvm/firecracker/releases/download/v1.17.0/firecracker-v1.17.0-x86_64.tgz -o firecracker-v1.17.0-x86_64.tgz
   echo '06094a1108ae9e82aa4c23a775aa92758f53f1175d422270d9d6162cb9ade558  firecracker-v1.17.0-x86_64.tgz' | sha256sum -c -
   tar -xzf firecracker-v1.17.0-x86_64.tgz
   sudo install -d -o root -g root -m 755 /usr/local/lib/firecracker/1.17.0
   sudo install -o root -g root -m 755 release-v1.17.0-x86_64/firecracker-v1.17.0-x86_64 /usr/local/lib/firecracker/1.17.0/firecracker
   sudo install -o root -g root -m 755 release-v1.17.0-x86_64/jailer-v1.17.0-x86_64 /usr/local/lib/firecracker/1.17.0/jailer
   ```

5. Build an image with the existing [tenant-image recipe](../script/tenant-image/README.md#operator-build),
   using its **static musl** runner build command, and record the source commit,
   image version and inventory result. Do not assume the build server's image
   directory exists. Pass that version and the intended sizing in a local
   first-install template to the procedure below.

6. Write capacity.json and apply the jobs slice as described below. With no
   Windows VM, set `windows_vm_bytes` to 0. `jobs_min_bytes` must be positive
   even without a Linux runner; 1 GiB gives the unused jobs slice a small cap.
   With `host_reserve_bytes` 6 GiB and a 79,872 MiB guest plus 2,397 MiB headroom,
   the fit is about 80.341 + 0 + 6 + 1 = 87.341 GiB, checked against actual `MemTotal`,
   not the rental's advertised memory. Keep the storage margins and tenant
   memory reserve unless there is a separate reviewed capacity change.

7. Choose the host's **explicit uplink** and public IPv4 address. Pass
   `--uplink IFACE` to `install.sh`; there is no default interface and no runtime
   route discovery. The installer writes both `/etc/motor-vm-helper.json` and
   root-owned `/etc/motor-network.json`. The helper and network loader refuse a
   missing/down interface or one without that public IPv4 address. Once the
   configs are installed, install the shared outbound policy with:

   ```sh
   sudo python3 script/runner/install-job-network.py --apply \
     --uplink <uplink> --public-ip <public IPv4>
   sudo python3 script/runner/install-job-network.py --check
   ```

   This activates only the outbound-network policy unit, not the host agent or
   VM helper, and adds no inbound agent allowance. The policy can be checked
   before a tenant/helper starts: the set of tenant TAP interfaces allowed
   through the base policy remains empty, so no tenant traffic is authorized.
   Keep these settings consistent with the helper; the installer refuses a
   mismatch. On an existing host, stop/drain the helper and agent before
   changing the uplink. To keep the current network policy on upgrade, explicitly
   pass the host's configured uplink and public address. The helper requires both.

The renderer checks that every CPU named by the tenant layout is online on this
host and excludes `12-15,28-31` only when `capacity.json` budgets memory for a
Windows VM. First-install templates do not bypass provision.py's sizing,
resolver or CPU validation.

## What gets installed

| Path | Owner, mode | Source |
| --- | --- | --- |
| `/usr/local/bin/motor-host` | root, 0755 | `cargo build --release -p motor-host` |
| `/usr/local/libexec/motor-vm-helper` | root, 0755 | `cargo build --release -p motor-vm-helper` |
| `/etc/systemd/system/motor-vm-helper.service` | root, 0644 | `crates/motor-vm-helper/systemd/` |
| `/etc/systemd/system/motor-host.service` | root, 0644 | `crates/motor-host/systemd/` |
| `/etc/motor-host/host.json` | root, 0644 | `hosted_host.py host` |
| `/etc/motor-vm-helper.json` | root, 0644 | `hosted_host.py helper` |
| `/etc/motor-network.json` | root, 0644 | explicit uplink/public IPv4 shared with the outbound-network loader |
| `/etc/motor-host/provision/tenant-1.json` | root, 0644 | first install: `hosted_host.py tenant`, `script/hosted-host/tenant-1.json` plus the subject; afterwards the installed record is kept |
| `/etc/motor-host/capacity.json` | root, 0644 | written by the operator; see [Host capacity](#host-capacity) |
| `/etc/motor-host/tenants.json` | root, 0644 | created as `{}`; `provision.py` adds the tenant |
| `/etc/motor-host/keys/{host-signing.key,tls.crt,tls.key}` | motor-host, 0600 | `motor-host keygen`, only when all three are absent |
| `/var/lib/motor-host/` | motor-host, 0700 | the agent's durable journal |

New helper configs omit `loader`. Existing configs may keep the field; the
helper ignores it and does not require the binary.

`motor-host` is a system account with no home and no login shell. It is the
only uid in the helper's `allowed_uids`, and its group is the helper socket's
group. Its unit runs with no capabilities, `NoNewPrivileges`, a private `/tmp`
and devices, and `ProtectSystem=strict`: only `/var/lib/motor-host` and its
runtime directory `/run/motor-host` (the admin socket) are writable. It starts
after, and requires, `motor-vm-helper.service`.

The host config listens on `0.0.0.0:8443` (IPv4) with resolvers 1.1.1.1 and
9.9.9.9 and storage `/var/lib/motor-vm`, and has no `fake_broker_url`.

### Sizes beside the runner

For example, consider a server with 16 cores / 32 threads where thread *n* and
*n*+16 share a core and a separate Windows VM owns 12-15 and 28-31. A small
tenant configuration on that layout uses:

- `cpuset` `8-11,24-27`: both threads of four cores, none of them Windows's.
  The tenant's CPU quota follows its leased vCPUs (one while idle).
- `vcpu_ceiling` 8, the size of that cpuset.
- `guest_ram_mib` 28672. In this shared tenant VM mode, a lease for `v` vCPUs
  lets its job use `memory_max(v) = max(16 GiB, 3.5 GiB × v)`, which is 28 GiB at
  8 vCPUs; a 16 GiB guest would let a full-size job be killed for memory the broker
  granted. (16 GiB of guest RAM is enough only for a vCPU ceiling of 4.) The
  size is a cap, not an up-front allocation: guest RAM is file-backed and
  allocated as the guest touches it, and an idle tenant is snapshotted to disk
  and stopped after `idle_suspend_s` (600 s).
- `disk_quota_bytes` 107374182400 (100 GiB), so the in-VM runner's compile
  cache is 25 GiB (a quarter of the disk, at most 200 GiB). The tenant disk is
  on `/srv/build`. A tenant disk only grows, offline, with `provision.py resize`
  ([`script/tenant-provision/README.md`](../script/tenant-provision/README.md#offline-resize)).
  On an image that lists the `sparse-v1` capability a new disk is sparse: only
  the blocks the guest writes occupy the host.
- `tap_index` 1 (tenant uid 400001), `io_weight` 100, the provisioner's other
  defaults.

`provision.py` checks bytes before it allocates anything, with the storage
rule motor-host also applies on every admission and heartbeat: free space must
cover `host_floor_bytes` (128 GiB), a suspend reserve of the guest RAM while
`idle_suspend_s` is above 0, the `storage_margin_bytes` and
`growth_allowance_bytes` from `capacity.json`, 2 GiB for filesystem metadata
and, for a new size base, guest RAM plus 512 MiB. For this tenant (28 GiB,
idle 600, base absent) that is 266.5 GiB free. A fully allocated disk (an
image without `sparse-v1`) also takes its whole quota at once, which this
check does not count, so leave that much more. motor-host refuses new leases
when free space falls below its threshold (here 164 GiB) and resumes only
8 GiB above it. On a host that also runs `motor-runner serve`, the provisioner
also reads each runner's `--free-space-floor-bytes` and state root from its
live arguments. If a runner's state is on the same filesystem as
`/var/lib/motor-vm`, the free space left after the disk, snapshot and base
must stay at or above that runner's refusal floor, where the runner starts
refusing jobs. Otherwise provisioning refuses with "would leave X GiB free ...
below motor-runner pid N's refusal floor Y GiB". Between the floor and the
eviction threshold the runner evicts idle workspaces, least recently used
first, sooner than it would without the tenant. Besides admission-time cleanup,
tenant runners and other runners with `--free-space-eviction-bytes` set check
every 30 seconds and reclaim below their eviction goal, even while jobs are
running or the runner is drained. Running and queued workspaces and other live
claims retain the same protections as at admission. Boat keeps its separate
reserve-file upkeep, and macOS VM runners keep their fixed thresholds and
admission-time cleanup instead of the timer. Pass `--tenant-disk-quota-gib`
at a first install to change the disk size.

The guest advertises
`memory_max` of its placeable size: 28,672 − 2,048 = 26,624 MiB places
leases of up to 7 vCPUs ([hosted-cutover.md](hosted-cutover.md#enable-on-one-machine)).
The host also subtracts each reserved lease's requested memory from its tenant's
advertised free memory, so the figure accounts for every job the heartbeat lists.

### Growing the tenant

As a worked example on this server: switch tenant 1 to an image that lists the
`resize-v1` capability, then resize it offline (`provision.py resize`, both
host services stopped) to 24 vCPUs on `0-11,16-27`, 78 GiB (79,872 MiB), a
600 GiB sparse disk, a permit budget (`max_weight`) of 64 and
`idle_suspend_s` 0. The tenant's cpuset excludes the Windows VM's CPUs. The
tenant then advertises at most 77,824 MiB, so the broker's ceilings for the
host are `max_job_vcpus` 21 and `max_job_mem_mib` 75,264. Headroom defaults to
and must be at least `max(2048, ceil(guest_ram_mib * 3 / 100))` MiB. The memory fit is
(79,872 + 2,397) MiB + 16 + 6 + 24 GiB = 126.341 GiB, or 135,657,422,848 bytes.
This exceeds the measured 134,647,791,616-byte `MemTotal` by 1,009,631,232 bytes:
the example is refused unless the guest or another memory reservation is smaller.
At idle 0 the storage threshold is 136 GiB, the release
point 144 GiB and the operating requirement 208 GiB; the resize itself needs
288.5 GiB (309,774,516,224 bytes) free while its new size base is absent.

### Host capacity

The helper, motor-host and `provision.py` all read
`/etc/motor-host/capacity.json` (root-owned, mode 0644, never group- or
world-writable) and require the jobs-slice drop-in that
`provision.py apply-jobs-slice` writes from it. Without both, the helper
refuses to start any tenant, motor-host refuses every lease while still
sending heartbeats, and `install.sh --check` fails. Install them before the
host binaries; the file's contents and the rendered slice limits are in
[`script/tenant-provision/README.md`](../script/tenant-provision/README.md#host-capacity-and-the-jobs-slice).
A helper start refusal (capacity, memory fit, the slice's live cap, a pending
resize journal) ends the lease before Run as a retryable `hosted_host_full`;
motor-host logs `tenant_start_refused` with the case, advertises nothing for
the tenant and retries its start at most once a minute.

Tenant mode uses the registered tenant ceilings. Per-job mode uses explicit
host-level admission and VM settings rather than a snapshot slot pool; see
[Per-job mode settings](#per-job-mode-settings).

## Per-job mode settings

For helper-backed Linux hosts, set `mode: "tenant"` (default) or `"per_job"`.
Per-job startup requires a configured helper and an active, published and
verified job image generation. Missing prerequisites refuse startup before
serving leases. Every field of `per_job` is required, with no missing, null or
defaulted values. See [switching modes](#switch-a-drained-host-between-modes).

The installer accepts `--mode per_job --per-job-settings /path/to/per-job.json`.
The file is the complete `per_job` object, with explicit operator values for
every field below, including `vcpu_ceiling` and `permit_budget`. It is copied
into the rendered host config without supplying defaults. A missing file or
field refuses installation and names the missing input. Before installing any
account, binary or config, the installer runs the built
`motor-host check-config <rendered-host.json>` to check the schema and CPU bounds
using the same rules as startup and the host's online CPU count. This check opens
no journal, key or socket and does not enable the per-job runtime. `--check` and
`--start` read the mode and settings from the installed host config. Without
`--mode per_job`, the installer keeps the tenant-mode config bytes unchanged and
writes no `per_job` object.

`check-config` refuses a per-job settings file without
`workspace_growth_reservation_bytes`, so add the field when installing a build
that requires it.

Here VMM means the Firecracker virtual machine monitor process, and OOM means
out of memory.

| Setting | Unit | Meaning |
| --- | --- | --- |
| `fork_checkouts` | boolean | Copy a new worktree’s checkout disk from the repository’s chosen warm disk. When false, new worktrees start empty. |
| `vcpu_ceiling` | vCPUs | Maximum job size; 1 through the helper's online CPU count. |
| `permit_budget` | vCPU permits | Host admission budget with CPU overcommit; at least `vcpu_ceiling`, at most four times online CPUs. |
| `host_reserve_mib` | MiB | Available-memory floor at both the host and job-VM slice limits for admission and pressure reclamation. |
| `critical_free_mib` | MiB | Free job-VM memory at or below which a pressure episode stops the running VM furthest above its stated memory plus `per_vm_overhead_mib` at once, instead of waiting `reclaim_timeout_ms` for its balloon to reclaim. When every VM is within its stated memory, it stops one of them, because admission overcommits memory and all of them would stand still: the latest started one that holds at least this much RAM, or else the one that holds the most. A VM that runs alone is not stopped. Above this level a VM within its stated memory is never stopped. It must be greater than 0 and less than `host_reserve_mib`. |
| `boot_reserve_mib` | MiB | Added to each job's stated memory debit until its runner answers hello, including queued jobs. |
| `per_vm_overhead_mib` | MiB | Added to stated memory when computing a VM's positive resident-RAM overage. |
| `unused_memory_hold_percent` | percent (0–100) | Share of each running job's unused stated memory that admission keeps back. |
| `reclaim_timeout_ms` | milliseconds | Wait after balloon inflation before rechecking pressure and possibly stopping that VM. |
| `hysteresis_mib` | MiB | Available memory above the reserve at both limits needed to deflate balloons. |
| `workspace_disk_cap_bytes` | bytes | Sparse workspace-disk size cap, enforced by the helper. Raising it grows each existing checkout disk to the new cap the next time a job claims it (the helper extends the file, the guest grows its filesystem at boot); lowering it never shrinks a disk. A helper older than this rule refuses a grown disk, so roll the helper back only with the cap unchanged. |
| `workspace_growth_reservation_bytes` | bytes | Maximum physical growth reserved per active checkout disk (attached, queued or recovering), capped at the disk's remaining growth. Must be positive, no greater than `workspace_disk_cap_bytes`, and a multiple of 4096. A job growing beyond this reservation consumes the storage threshold margin rather than reserving its entire disk cap in advance; the disk cap and storage admission threshold still apply. |
| `boot_deadline_ms` | milliseconds | Bound from boot start to runner hello, excluding disk recovery. |
| `recovery_timeout_ms` | milliseconds | Bound from recovery VM start; expiry stops recovery and deletes its workspace disk. |
| `exit_evidence_bound_ms` | milliseconds | Maximum wait from discovering a gone VMM for durable exit/OOM evidence. |
| `teardown_timeout_ms` | milliseconds | Bound on failed guest-channel teardown before the VM is stopped. |

First-account toolchain copies run before the boot clock under a [separate preparation deadline](../crates/motor-host/README.md#account-image-preparation).

Per-job startup verifies the published image hashes before binding the admin
socket. The scan can take tens of seconds for large images; a missing admin
socket during that interval does not by itself mean startup is hung.

### Per-job exit evidence and workspace recovery

The exit-evidence clock starts when the host first observes that a VMM is gone,
not when the guest requests its normal reboot. A missing receipt at
`exit_evidence_bound_ms` settles an otherwise unknown result as lost and
quarantines the workspace. The host calls the helper's `stop_job` before
detaching that disk: an exited VMM and an acknowledged exit receipt do not by
themselves release the helper's disk ownership. Recovery also releases finished
jobs recorded by this host before starting, including records left by an older
host. It never stops an unrelated holder to force a disk available.
Failed helper stops on the evidence-gap path retry and warn at most once every
five seconds per job; this retry timer is process-local and resets on restart.
The evidence-bound terminal is published to replay and an attached caller in
the gap's tick even if helper cleanup fails. The execution remains unended and
the disk stays attached until the helper stop succeeds; result delivery does
not authorize workspace recovery or disk reuse.

A refused recovery start moves to disk deletion. Failed cleanup retries at most
once every five seconds per disk, with one warning per attempt; the retry time
survives host restarts. Memory and a CPU permit are debited only after recovery
starts and until its VM is stopped or proven absent. Waiting for images or for
a different VM to release a disk does not reserve recovery VM capacity.

A late helper exit receipt is still acknowledged and its job's helper resources
are released. Receipts contain OOM and egress measurements, not the command's
result. A late guest terminal can replace an evidence-gap outcome only before
any terminal has been committed to replay or delivered to the caller and before
usage has been queued or accepted. Otherwise the first published outcome stands.
Publishing the gap's unknown terminal commits that outcome even while helper
cleanup is pending, so a later guest terminal cannot replace it. There is no
additional late-result grace period.

Job relay opens do not retry a missing or refused VMM socket while holding the
helper lock; their handshake has a two-second total budget. This keeps a normal
guest reboot from imposing the legacy tenant relay's ten-second connect wait
on exit collection. Missing final OOM evidence remains unknown, never zero;
helper errors identify whether OOM-file reading, egress measurement, or exit
record persistence failed.

`per_job_mode_refuses_each_unset_setting_without_defaults`,
`complete_per_job_config_selects_image_managed_runtime`
(`crates/motor-host/src/main.rs`) and the configuration tests in
`crates/motor-host/src/config.rs` cover parsing and CPU validation. These are
not real-VM qualification. No server-specific values belong in this document.

Per-job admission reserves each claim before evaluating the next against the
same sample: permits, stated memory plus boot reserve (never burst), disk growth,
generation and replay. A claim that passes the memory check holds its memory
debit until boot or execution end; boot replaces that reservation with the
booting debit. Both reservations and booting debits reduce advertised free
memory. A job queued behind another job on the same checkout disk skips the
claim-time memory check and reserves no memory until it can boot, so a job
waiting for its checkout does not hold memory it cannot use yet.
After runner hello, memory counts through host-measured
available memory. The host measures `/proc/meminfo`'s `MemAvailable` and the
job-VM cgroup's room from
`/sys/fs/cgroup/motorvm.slice/{memory.max,memory.current,memory.stat}`. In per-job
mode, the helper creates the slice and checks its configured memory ceiling at
startup and on every `per_job_readiness` check, before any job starts, and each
job start checks it again. The ceiling is a runtime systemd property, so a host
reboot removes it; the helper's startup creates it again. Slice room
is `memory.max - (memory.current - file)`, floored at zero, with file pages
counted as reclaimable but anonymous, kernel and other charged memory not counted
as free. The slice uses `host_reserve_mib` as its margin too: VM residency can
grow by GiB between probes and before reclaim takes effect. The reserve is
subtracted once from the smaller of host `MemAvailable` and slice room, not
twice from the same memory. That headroom governs admission and balloon
reclamation, so slice pressure triggers reclaim even when the host has free
memory. Missing, unreadable or invalid slice files withdraw capacity. Samples
may be at most 30 seconds old or one second ahead of a caller's clock; missing
samples remain stale.

A registered-host token may carry `mem_burst_mib`. With `v` vCPUs, the host
accepts either `min(floor(mem_mib / 2), 8192)` or, when `mem_mib < 2048 × v`, a
burst that keeps `mem_mib + mem_burst_mib ≤ 2048 × v + min(1024 × v, 8192)`.
The second form lets a job that reserves less than 2 GiB per vCPU keep the stop
point it would have had at 2 GiB per vCPU. When burst is enabled, the broker
uses the greater of the original burst and `L − mem_mib`, where `L` is the old
default stop point: 2 GiB per vCPU clamped to the host's per-job memory ceiling,
plus the original burst on that clamped amount. Boat tokens cannot carry a burst.
The per-job VM's systemd job limit is `mem_mib` plus the accepted burst, or
`mem_mib` alone when the claim is absent. Its guest RAM is `ceil(limit / 0.75)`
MiB. Usage above the reservation (`mem_over_mib_ms`) is still measured above
`mem_mib`, not above the limit.

Same-workspace jobs queue until the disk is detached; quarantined disks refuse
claims as `host_full`.
The server treats each checkout copy as an ordinary workspace disk.
Admission reserves at most 64 distinct job workspace disk attachments, the same
limit as the warm list. A queued job reserves its disk's slot before boot, so
simultaneous claims cannot exceed the limit. The 64th disk can be admitted; at
64, a job needing another disk is refused before start as `host_full`, as when
permits run out. A job for a disk already attached or queued shares its slot and
can still queue if the other admission checks pass. Idle cached disks take no
attachment slot until admitted again.
Warm heartbeat entries describe workspace disks; `tenant_disk` is omitted. In
per-job mode, a checkout disk with no waiting successor reads idle as soon as
its attached job has a stored terminal result, even while the VM is tearing
down. This lets the checkout's next job be placed on the server that holds its
warm disk instead of building cold elsewhere. It reads busy again if teardown
still holds it 60 seconds later. A running job, a waiting successor, quarantine,
or recovery keeps the disk busy. Admission still queues a new job behind the
attached VM until the disk is released. The change reaches the broker in the
next heartbeat, sent as soon as the state changes. Recovery consumes capacity too.
In per-job mode, after refusing a lease for lack of memory, the host sends its
next heartbeat at once when its placeable memory is below what it last advertised.

Tests: `stored_terminal_makes_attached_disk_idle_for_at_most_sixty_seconds`,
`terminal_disk_still_queues_successor_until_vm_release`, and
`heartbeat_step_publishes_terminal_disk_idle_and_expiry_while_attached`.

Per-job callers read sequenced job records from the host's replay store. Runner
heartbeats are forwarded live with their queue timing unchanged; they are not
stored or replayed on reattach. Quiet attached streams get a keepalive about
every 10 seconds. Before the command starts, the host repeats only a runner
heartbeat already delivered to that attachment, or sends `queue_wait_ms: 0`
until a fresh runner sample arrives, preserving the paused capacity-queue budget
used during workspace-disk ownership waits and VM setup. After command start,
the host can send a bare keepalive.

A guest can't power off while the preparation of its job still runs. When the
runner reports that a stopped preparation didn't return, the host stops the VM
once the job's terminal is stored, or after 15 seconds without one. Test:
`an_overdue_setup_stops_the_job_vm_after_its_terminal_or_a_short_wait`.

Once the checkout disk is ready, the host also enforces the caller's queue-wait
budget plus a cancellation grace period. If that bound expires before VM boot
and Run delivery, the stored terminal is `refused_before_start` /
`queue_wait_exceeded`, with `ran: none` and zero usage; boot failures before
delivery still report `internal_failure`.

In per-job mode, a job waiting for its checkout disk starts only if there is
enough time left in its billing window to boot the VM, run for the full job
limit, and report usage. Otherwise the host refuses the job as never started
(`queue_wait_exceeded`); resubmit it to try again.

For an internal failure before Run delivery, once boot has started the
connection handler answers the live caller with `lease_refused`; before boot,
the stored terminal answers it. A later reattach still receives the unchanged
durable terminal.

### Switch a drained host between modes

Per-job mode can now start through the executable, but has not served production
jobs yet. Portable tests cover the wiring; they are not an end-to-end production
qualification. Keep placement drained through the switch and a binding canary.

Before switching:

1. Install matching `motor-host` and `motor-vm-helper` binaries. An older helper
   without `per_job_readiness` is refused, never treated as ready. Retain the
   tenant disks, registry entries, account bindings in `tenants.json`, keys and
   host journal for rollback. Each registry's `account` must match its binding's
   `sub` (the broker account subject). Switching back to tenant mode requires a
   complete helper remote-cache credential set for every bound account, even if
   per-job mode ran without those credentials. Install it using the
   [root credential command](#root-remote-cache-credential-command). The switch
   checks the retained disk, account binding and root-owned credential-set layout
   before stopping any service; it never reads key bytes.
2. Build the tenant image using the [image build procedure](../script/tenant-image/README.md),
   adding `--job-generation GENERATION` to `build.py build IMAGE_VERSION --runner ...`.
   Use the normal tenant image-switch procedure to install that image first, so
   the retained tenant image and job generation come from the same build. A
   completed build places `kernel`, `rootfs.ext4`, `toolchain.ext4` and its pinned
   manifest under `/var/lib/motor-vm/job-image-staging/GENERATION`. Do not rename an
   old generation or overwrite its files. The guest runner arguments are supplied
   by the helper on `motor.runner_args=`, not by a second host-side runner.
3. Prepare two operator-owned JSON files: the complete `per_job` settings object
   above, and the helper's `job_vms` object. The latter requires `uid_base`,
   `uid_count`, `memory_max_bytes` and `workspace_disk_max_bytes`; use an unused
   UID range and the host's actual memory budget. UIDs 400000 through 400255
   (`[400000, 400256)`) are reserved for tenant VMMs and must not overlap the job
   range. `uid_count` plus the number of registered tenants must be at most 254,
   the shared TAP allocation limit. Its positive, sector-aligned workspace
   maximum must cover `workspace_disk_cap_bytes`. No resource values are supplied
   by the switching script. These UID, TAP, memory and disk settings are checked
   before anything stops, using the target helper binary's read-only
   `check-config` command.

   The optional `job_vms.fixed_path_repositories` map enables fixed checkout paths per account. For example:

   ```json
   {"acct:<ULID>": ["/home/project"]}
   ```

   Replace the placeholder with a valid `acct:` or `org:` subject. Each list
   contains distinct absolute repository roots without whitespace, or `["*"]`
   alone. A missing map, missing account or empty list leaves fixed paths off. The map is part of
   the root-owned helper configuration, not the host's start request or guest
   input. Job VMs receive the policy for their account; Recovery VMs receive
   none. Malformed maps are refused at helper startup and by `check-config`.
   The list travels on a job VM's boot command line, so settings validation refuses
   lists too long to fit. Use `"*"` to enable every repository of the account, or list
   fewer roots.
4. [Drain the host](#drain-the-host-for-an-update), wait for `draining: true`, then
   run from the installed checkout:

   ```sh
   sudo python3 script/hosted-host/switch_mode.py per_job \
     --per-job-settings /absolute/path/per-job.json \
     --job-vms-settings /absolute/path/job-vms.json --generation GENERATION
   ```

   To install a matching binary pair during the switch, add
   `--install-binaries /absolute/path/release --expected-commit FULL_GIT_SHA`.
   Both executables must report that exact commit in `--version`; unstamped,
   missing or mismatched artifacts are refused before any service stops. Build
   them from the matching checkout:

   ```sh
   MOTOR_BUILD_COMMIT=FULL_GIT_SHA cargo build --release --locked \
     -p motor-host -p motor-vm-helper
   ```

   The switch retains
   each installed binary in a printed `motor-host.bak-*` or
   `motor-vm-helper.bak-*` rollback file beside its installed path, then installs
   the new files with atomic renames. Keep those rollback copies until the
   canary succeeds. Without the option, installed binaries are unchanged.

The script validates staged settings with `motor-host check-config` and
`motor-vm-helper check-config`, using the binaries in `--install-binaries` when
given, otherwise the installed pair. The helper preflight reuses startup's
read-only checks, including trusted inputs, registered tenants and job-record
parsing. It does not revalidate existing job records against new settings;
service startup still checks their compatibility while adopting them. Live
cgroup setup and VM reconciliation remain startup operations, not preflight
guarantees. If the helper fails or begins restarting while the script waits for
readiness, the switch fails immediately and prints its last 20 journal lines.
The script then obtains
a fresh broker drain acknowledgement, and waits up to `--timeout` seconds (300 by
default) for work to finish. In per-job mode, `host-status` additionally reports
`active_job_vms` (including pending teardown) and `active_recoveries`; both must
be zero along with `active_leases`. If an older host reports `active_fills`, it
must also be zero. A timeout names the remaining work, exits nonzero and leaves
placement drained.

It stops `motor-host`, explicitly sends the
helper's clean `stop_tenant` operation for each retained tenant, checks that both
the stop reply and the helper's subsequent `adopt` inspection both report
`running: false`. It also refuses if the tenant home's `running.json` (a VM that
has not completed a clean stop) or `unclean-stop.json` (a recorded failed guest
flush) remains. **Only after that proof does it stop the helper service.**
Never kill the helper or its cgroup while a tenant VM runs. A timeout or dirty
stop aborts the switch and resumes the original services, still drained.

After the replacement helper is ready, the switch to `per_job` publishes the
generation through that helper's `publish_job_images` operation, which verifies
the staged artifacts and creates a read-only, hash-pinned publication. The
helper that will run the job VMs publishes, because the helper it replaced may
apply different image checks. A refused publication restores the original
configs, binaries and services, still drained.

Every failure from the first service-stop attempt triggers restoration and
exits nonzero. Before config replacement, the original configs remain in place
and the script starts the helper (an idempotent operation if still running),
then `motor-host`. After replacement, it stops the replacement host, clean-stops
any tenant it woke before stopping helper, atomically restores the exact original
config bytes and any saved binaries, and starts helper then host in the old
mode. It waits for the restored host's drained admin socket. If restoration
itself fails, the error names each service's actual state and identifies the
config and binary files left on disk, with hashes and binary rollback-copy
paths. Do not undrain; repair the named failure before retrying.

After installing the mode settings, the script starts the helper, then selects
the initial generation while `motor-host` is stopped:

```sh
sudo -u motor-host /usr/local/bin/motor-host select-job-images \
  /etc/motor-host/host.json GENERATION
sudo /usr/local/bin/motor-host check-config /etc/motor-host/host.json
```

These commands are shown for diagnosis; the script runs them itself. Selection
takes the server's exclusive journal lease and uses the same durable image
publication path as running admin publication. It refuses unknown or unverified
generations and cannot replace an established active generation. Subsequent image
rollouts use the running `publish_job_images` admin operation without restart or
drain; a restart never selects an older generation from a config file. Startup
requires helper `job_vms` configuration, a helper `workspace_disk_max_bytes`
at least as large as the host's workspace cap, an active generation in the
journal, and that generation still published with verifying files.

The script rechecks host config, starts `motor-host` and waits for its drained
admin socket. It does not undrain or manufacture a canary. Run a real lease from
the caller with `placement_hint.host` explicitly set to the installed host id;
check command output, returned files and successful completion. Only after that
canary succeeds:

```sh
sudo python3 script/hosted-host/hosted_host.py undrain-host
```

A host whose journal holds per-job state (jobs, checkout disks or image
generations) starts only with `mode: "per_job"`. With another mode, or without
`mode`, `motor-host` stops at once with an error that names the setting, before it
stops a VM or deletes a disk: tenant mode is the default, so one missing line
would otherwise delete every checkout disk. Tests:
`a_journal_with_per_job_state_opens_only_in_per_job_mode`,
`jobs_disks_and_image_generations_each_bind_the_host_to_per_job_mode`.

For the same reason the switch back to tenant mode below no longer completes on
such a host: `motor-host` refuses to start with the tenant configuration, and the
host stays drained until `per_job` is selected again. To return to tenant mode,
drain again and run:

```sh
sudo python3 script/hosted-host/switch_mode.py tenant
```

This selects tenant configuration and restarts into the existing
[tenant rollback path](#per-job-mode-rollback), not a second cleanup procedure.
Helper `job_vms` settings remain available while old job records reconcile.
Tenant startup must complete recovery and install the helper's current
credentials before its admin socket becomes ready. Keep the host drained until
a binding tenant-mode canary succeeds, then undrain explicitly. Any failed step
leaves the drain in place; never delete a tenant disk or the journal to retry.
The mode-switch script uses `check-config` plus helper readiness; the installer's
tenant-only helper renderer is not the validator for this per-job configuration.

Tests: `script/hosted-host/test_switch_mode.py`,
`server::job::tests::startup_tests` in `motor-host`, and the root-only filesystem
test `isolated_readiness_lists_only_published_verified_generations` in
`motor-vm-helper`. The filesystem test starts no VM or services; it does not
replace the live canary.

### Build a job image on a serving per-job host

Use the [image build procedure](../script/tenant-image/README.md) for the runner
and tool prerequisites. No drain is needed. From the repository root:

1. Pick an owner name unique to this build. Reserve at least the build budget
   plus 1 GiB to cover rounding the floor up to a whole GiB. For a 64 GiB budget:
   `sudo python3 script/hosted-host/hosted_host.py storage-reserve --owner image-build --gib 65 --ttl-s 14400`.
   Choose a TTL that covers the build. Do not start if `ok` is
   false; `short_bytes` reports the remaining deficit after eviction.
2. Round `threshold_bytes` from the reserve reply up to GiB:
   `(threshold_bytes + 1073741823) // 1073741824`. Pass that integer as
   `--free-floor-gib` to `script/tenant-image/build.py build` along with the
   64 GiB `--build-budget-gib` (or your chosen budget). Build on the host's
   managed storage filesystem, using the normal operator-host output root.
3. Release the reservation as soon as the build ends, whether it succeeded
   or failed: `sudo python3 script/hosted-host/hosted_host.py storage-release --owner image-build`.
   The built files already count in filesystem usage, and publication makes its
   own storage check, which would also count a reservation still held.
   `host-status` lists live reservations. A restart drops them; the builder
   still enforces its own free-space floor.
4. Publish the completed generation on the running host:

   ```sh
   sudo env PYTHONPATH="$PWD/script/hosted-host" python3 - GENERATION <<'EOF'
   import sys
   from hosted_host import admin_exchange, render_json
   reply = admin_exchange({"op": "publish_job_images", "generation": sys.argv[1]}, timeout=3600)
   print(render_json(reply), end="")
   sys.exit(0 if reply.get("ok") is True else 1)
   EOF
   ```

   If publication is refused for space, it needs more room than the host can
   free now; retry after running jobs end.

### New per-job worktrees

An existing checkout disk keeps its own files. For a new worktree with
`fork_checkouts: true`, the helper copies an eligible warm checkout disk of the
same repository and account. This happens at the caller's first `have`, whose
first repository names the worktree's own. The reply then lists the commits the
copy holds, and the caller uploads only what is missing.

- If the copy takes longer than 3 seconds, the host answers that it holds
  nothing, and the caller sends its whole history. The copy continues, and the VM
  boots from it once it is finished.
- If no disk was copied by then, the host tries again at boot, after Run named
  the repository. A recorded copy is never replaced, even if Run names another
  repository.
- If no donor can be copied, or forking is disabled, the new disk starts empty.
- A job that ends before its VM boots leaves the copied disk for the worktree's
  next job. Until a VM has run from it, that disk is no donor. It is evicted under
  disk pressure like any other idle disk.

The log line `workspace_forked` has `step="have"` or `step="boot"`. Tests:
`crates/motor-host/src/server/job/tests/have_copy_tests.rs`.

### Root remote-cache credential command

Install or replace the helper's complete set for an account as root:

```sh
sudo /usr/local/libexec/motor-vm-helper set-remote-cache --account <account> \
  --config /absolute/root-only-dir/config.json \
  --read-key /absolute/root-only-dir/read-key \
  --write-key /absolute/root-only-dir/write-key
```

Omit `--write-key` for a read-only set. The account is the identity used in job
starts, not a tenant name. Arguments are file paths, never literal secrets.
Sources must be root-owned regular files, at most 64 KiB each, with absolute,
symlink-free paths and no group/other-writable ancestors; keys must have no
group or other permissions. Validation matches `set-remote-cache` in the tenant
provisioner: config schema, account subject, tenant prefix and key generations.

The helper atomically replaces `/var/lib/motor-vm/remote-cache`'s account set
(root-owned directories 0700, files 0600) and syncs it before success. Replacement
needs no drain or restart and applies at the next VM start; running VMs keep
their original set. Jobs receive the config and read key. A job VM's runner
receives the write key only when the helper has verified its cache-write grant;
the job's processes still see only a socket. See
[Job writes to the remote cache](#job-writes-to-the-remote-cache). Recovery gets
neither keys nor a virtual network interface (TAP).
The helper delivers a read-only, nonce-bound credential drive; the guest consumes
it into tmpfs. `motor-host` never reads or relays key bytes, and no key is stored
on a workspace disk, published image, replay store or log. See the
[helper credential rules](../crates/motor-vm-helper/README.md#credential-store)
for the named tests and the [rollback credential gate](#per-job-mode-rollback).

### Claim log and rate comparison

Both modes log one `run_claim` record per authenticated Run admission attempt,
not per Attach or guest Run frame. It carries `jti` (the token's unique job
identifier), `mode` and `result`
(`admitted`, `waiting` or `refused`); refusals add wire `reason` and `cause`.
`quarantined_workspace` is a separate cause. `job_host_stop` records carry the
`jti` and cause even for a stop before `started`. Tokens and credentials are not
logged. Keep raw `journalctl -u motor-host -o json` JSONL, including records
bracketing the comparison window and later stops for that window's jobs.

`scripts/export-per-job-rates.py` combines those journals with JSON arrays of
**broker-accepted usage bodies**, never the host's pending outbox. Its config
has `window: {start_ms, end_ms}`, distinct `tenant_host` and `per_job_host`
labels, `canary_jtis`, and `tolerances: {lost, host_stop, hosted_host_full}` as
absolute rate fractions. Choose each tolerance before comparing.

```sh
python3 scripts/export-per-job-rates.py --config comparison.json \
  --max-gap-ms <maximum-log-silence-ms> \
  --tenant-journal tenant.jsonl --per-job-journal per-job.jsonl \
  --tenant-usage tenant-accepted.json --per-job-usage per-job-accepted.json \
  > evidence.json
python3 scripts/per-job-rates.py evidence.json
```

`--max-gap-ms` is required, with no default. Coverage means bounded log silence,
not proof that no record was lost: a longer gap, boot change or journal cursor
sequence-ID change splits coverage. Coverage is never extrapolated beyond
recorded timestamps; sparse logs may need a periodic coverage marker. The
comparison fails without reporting rates if either log does not cover the window.

The denominator is distinct authenticated Run `jti`s claimed in
`[start_ms, end_ms)`, including refusals before Run, excluding recorded canaries.
Usage and stop evidence for that cohort may arrive after the window. The three
compared numerators are lost usage, host OOM/pressure usage or host stop records,
and identifiers refused `host_full` at least once for a non-quarantine cause
(reported as `hosted_host_full`). Quarantine refusals are reported separately.
The comparator exits 0 within tolerance, 1 above tolerance, and 2 for invalid or
incomplete evidence. `scripts/test_per_job_rates.py` covers the fixture and
coverage refusal; these rates are evidence for operator review, not an automatic
authorization to switch modes.

## Job writes to the remote cache

An account can let its jobs on this host save compiler results into its remote
compile cache. [Job writes to the remote cache](compile-cache.md#job-writes-to-the-remote-cache)
describes what jobs can then do: create-only uploads, the per-job write
budgets and the counters. This section covers the operator's part.

The broker keeps a per-account job write setting, off by default, and turns it
on by adding the signed `cache_write` claim to the account's run tokens.
`motor-host` decides once, when an execution is first admitted: the job may
write only if the claim is true, the account's remote-cache set holds a write
key, and the emergency write block is not set. Boat hosts never write. A later
reconnect or attach token never changes the decision, in either direction.
ccache stays read-only on every host.

### Before enabling an account

1. Install `motor-host`, the helper and the runner images that read the claim,
   while the broker does not yet send it to the account. Once a token carrying
   the claim has been admitted, rolling `motor-host` back to a version that
   cannot read it is unsupported until those job records have aged out.
2. Give the account's remote-cache set a write key: in tenant mode with
   `provision.py set-remote-cache` (see the
   [provisioning guide](../script/tenant-provision/README.md)), in per-job mode
   with the [root credential command](#root-remote-cache-credential-command) and
   `--write-key`.
3. In per-job mode, configure the helper's own token check; see
   [Per-job mode: the helper's check](#per-job-mode-the-helpers-check).
4. Run the [create-only probe](#run-the-create-only-probe) against the
   account's live store. It must pass.
5. Only then ask the broker operator to turn on the account's job write
   setting.

The probe pass is the operator's precondition, a rollout step and not a CI
check: nothing records it or checks it automatically. If the store fails the
probe, leave job writes off. There is no fallback to overwriting.

To turn writes off again, ask the broker operator to turn the setting off, so
new admissions are read-only. Jobs already admitted keep their decision, so
also set the [emergency write block](#set-or-clear-the-emergency-write-block)
or stop those jobs.

### Run the create-only probe

The probe checks that the account's store creates an object only when no
object of that name exists, and never overwrites one; the four cases are listed
in [the probe's description](compile-cache.md#create-only-probe). It is a tenant
operation on `motor-host`'s admin socket and runs through that tenant's runner
with the account's provisioned keys. It runs on a serving host: no drain is
needed, but it waits for any provisioning of that tenant to finish and keeps
provisioning out while it runs. `account` must be the tenant's bound account
subject, as in `tenants.json`.

```sh
sudo python3 - tenant-1 '<account subject>' <<'EOF'
import json, sys
sys.path.insert(0, "/srv/build/src/motor/script/hosted-host")
import hosted_host
reply = hosted_host.admin_exchange(
    {"tenant": sys.argv[1], "op": "remote_cache_create_only_probe",
     "account": sys.argv[2]}, timeout=180)
print(json.dumps(reply, indent=2))
sys.exit(reply.get("exit_code", 1))
EOF
```

The reply is `{"ok": ..., "exit_code": ..., "cases": [...]}`, with one entry per
case giving its `name`, `ok` and `detail`. `exit_code` is 0 only when every
case passed. A failed case's `detail` is one of `unexpected_status_or_bytes`,
`timed_out`, `remote_cache_unavailable`, `remote_cache_account_mismatch`,
`remote_cache_write_key_missing` or `remote_cache_write_blocked`; the store's
own error text is never shown. The probe is refused while the emergency write
block is set. `motor-host` does not record the result.

The probe objects use fresh names that sccache never asks for. Nothing can
delete them through the gateway, so they expire under the bucket's lifecycle
rule. The older `remote_cache_probe` operation, which only reports that a tenant
supports provisioning, is unchanged.

A per-job host does not forward the probe to job VMs. Run it from a tenant-mode
host whose tenant is provisioned with the same account's store and keys.

Tests: `probe_runs_with_an_active_lease_and_bound_account_without_recording_reports`,
`emergency_block_refuses_probe_by_name_before_waking_or_forwarding`,
`arbitrary_agent_details_and_inconsistent_reports_are_never_echoed`
(`crates/motor-host/tests/it/transport/create_only_probe.rs`).

### Set or clear the emergency write block

The block is a host-wide switch that only takes job writes away; it never
grants them. Set it with the host admin operation
`{"op": "set_remote_cache_write_block", "blocked": true}` and clear it with
`"blocked": false`:

```sh
sudo python3 - true <<'EOF'
import json, sys
sys.path.insert(0, "/srv/build/src/motor/script/hosted-host")
import hosted_host
reply = hosted_host.admin_exchange(
    {"op": "set_remote_cache_write_block", "blocked": sys.argv[1] == "true"},
    timeout=180)
print(json.dumps(reply, indent=2))
EOF
```

`motor-host` records the block in its journal, so it survives a restart. While
it is set, no new admission may write, in either mode, and the create-only probe
is refused. `motor-host` also sends the block to every running tenant runner
and job VM. From the moment a runner acknowledges, its job uploads are refused;
an upload still sending its body is aborted with no partial object left, and
one already fully sent completes. Reads and fills carry on.

The reply is `{"ok": true, "blocked": ..., "not_acknowledged": [...]}`.
`not_acknowledged` names every runner that did not confirm, because it could
not be reached or is too old to know the operation. A runner too old to know
the block also ignores the claim, so its jobs are read-only anyway. For any
other runner listed, stop its write-enabled jobs. A tenant runner that wakes
while the block is set gets it before any lease. A job VM that boots while it
is set gets it before its job starts, and is stopped if it has not
acknowledged after three attempts.

Tests: `admin_block_persists_and_names_all_unacknowledged_runners`,
`runner_waking_after_block_gets_deny_before_read_only_lease_delivery`,
`older_runner_refusal_does_not_prevent_read_only_admission`
(`crates/motor-host/tests/it/transport/write_block.rs`),
`block_reaches_each_running_job_vm_and_reports_unknown_runner_controls`,
`block_set_during_boot_retries_failed_resync_and_stops_unacknowledged_vm`
(`crates/motor-host/src/server/job/tests/write_block_tests.rs`).

### Per-job mode: the helper's check

In per-job mode the root helper does not take `motor-host`'s word that a job
may write. When an execution is first admitted with a true claim and no block,
`motor-host` passes the raw run token to the helper before answering the
client. The helper verifies the token's signature, issuer, audience, run
purpose and expiry itself, against its own clock and with the broker's signing
keys, which it fetches itself. It accepts no key, host id or time from
`motor-host`. If the helper refuses, the job still runs, read-only.

Two optional fields in `/etc/motor-vm-helper.json` configure the check:

| Field | Meaning |
| --- | --- |
| `host_id` | This host's registered id, the same value as `host_id` in `/etc/motor-host/host.json`. Tokens for any other host are refused. |
| `jwks_url` | Overrides the address the helper fetches the broker's signing keys from. Tests point it at a fake broker; unset, the helper uses the broker's own address. |

The helper reads them at startup. The installer writes neither field, and a
helper without `host_id` grants no writes and logs
`helper cache writes disabled: host_id is not configured` when it starts. Set
`host_id` only on a per-job host that should admit job writes.

A verified token gives a grant for one boot of that job, for the account and
workspace the token names. A Start retried before the VM has booted reuses the
grant; any later Start for the same job is read-only. A grant that no Start
uses within the helper's start window (24 hours from the job id's creation
time) is discarded, and a helper restart drops
all grants, so those jobs boot read-only. The job VM's runner then gets the
write key on its read-only credential drive, and the job's processes see only
the socket.

The helper records which workspace a disk belongs to only when it creates the
disk for a verified grant. A disk created before that, including one first
created for a read-only job, stays read-only for every later job until it is
recreated. A write-enabled job VM can only create cache entries, not replace them.

Tests (`crates/motor-vm-helper/src/cache_write_tests.rs`):
`invalid_credentials_never_record_a_grant`,
`keys_supplied_by_host_cannot_authorize_and_requests_accept_only_raw_token`,
`missing_host_identity_and_failed_key_fetch_fail_closed`,
`verified_grant_retries_before_boot_but_cannot_be_rearmed_after_consumption`,
`verified_grant_binds_exact_job_subject_workspace_and_deny_flag`; and
`first_true_claim_sends_raw_token_before_lease_ok_even_if_helper_refuses`,
`reconnect_and_attach_never_send_a_grant_even_with_a_later_true_claim`
(`crates/motor-host/src/server/job/tests/cache_write_tests.rs`).

## Firewall

`script/runner/setup.sh` refuses every inbound allow except SSH. It has one
named exception: the host agent's port, IPv4 TCP only. `install.sh --start`
adds it and `install.sh --stop` deletes it, written exactly as

```sh
sudo ufw allow in proto tcp from any to 0.0.0.0/0 port 8443 comment motor-host-agent
```

and accepted only when the port is named. `script/runner/inbound_policy.py`
holds the check (setup.sh sends it to the server and runs it): with
`--host-agent-port 8443` it accepts that rule and a TCP listener on
`0.0.0.0:8443`; an IPv6 rule or listener for the port, a rule without the
comment or any other inbound allow is refused. When re-running `setup.sh` on
this server while the host is in service, set `RUNNER_HOST_AGENT_PORT=8443`;
without it setup.sh refuses the rule.

The check reads `ufw status verbose`. setup.sh used to read plain `ufw status`,
which never prints the `ALLOW IN` its check looked for, so it could not see an
extra rule.

## Procedure

1. From the operator machine, sync the build-server checkout with
   `script/runner/sync.sh`, or clone main on a fresh host as above.
2. On the server, check the prerequisites: the private `/var/lib/motor-vm`
   storage view ([linux-microvm.md](linux-microvm.md#install)), Firecracker and
   jailer 1.17.0 in `/usr/local/lib/firecracker/1.17.0/`, the qualified tenant
   image in `/var/lib/motor-vm/tenant-images/tenant-20261020-main-806a6d3-20261020T021255Z/`,
   (or the image built above, selected by a first-install template),
   and the `x86_64-unknown-linux-musl` Rust target. If preflight reports problems,
   the installer stops before changing installed files or creating the service
   account.
3. Build and install. The build runs as the checkout's owner, with
   `/srv/build/runner.env`, into `/srv/build/target`:

   ```sh
   cd /srv/build/src/motor
   sudo script/hosted-host/install.sh --checkout /srv/build/src/motor --build \
      --host-id <host-id> --tenant-sub <tenant-sub> --uplink <uplink>
   ```

   It creates the `motor-host` account, installs the binaries, shows each new or
   changed config and unit and installs it on `y`, generates the keys if none
   exist and prints the enrollment facts. It neither enables nor starts a unit
   and does not open the port. The public IPv4 address is discovered from the
   one global address on the machine; pass `--public-ip` if there is not
   exactly one. `--port` (default 8443) and `--tenant-disk-quota-gib` (default
   100) override the defaults. `--target-dir` selects a different build output
   directory. A declined change or any failed check exits
   nonzero.

   On a fresh host, `--tenant-template /path/to/tenant.json` overrides the
   first-install sizing **and image** without editing a tracked file. Copy
   `script/hosted-host/tenant-1.json`, omit its `sub` (the installer supplies the
   argument), and set `image_version`, `vcpu_ceiling`, `cpuset`, `guest_ram_mib`,
   `disk_quota_bytes`, `max_weight` and `idle_suspend_s` as needed. For the
   24-vCPU production-size control these are `24`, `0-11,16-27`, `79872`,
   `644245094400`, `64` and `0`. The helper takes the same rendered cpuset.
   After a record is installed the template option is refused; use the existing
   offline resize and image-switch operations. A missing helper registry is
   expected before provisioning on a first install, but `--check` and `--start`
   always require it.
4. Send the broker operator the enrollment block. It is five labelled lines in
   `register-host` argument order, then the filled-in command:

   ```text
   host_id: <host-id>
   public_key_hex: <64 lowercase hex: the host signing key's Ed25519 public key>
   endpoint: <public IPv4>:8443
   endpoint_spki_sha256: <43 characters: base64url SHA-256 of the TLS certificate's SubjectPublicKeyInfo>
   platform: linux-x64
   register-host <host-id> <public_key_hex> <public IPv4>:8443 <endpoint_spki_sha256> linux-x64
   ```

   Reprint it at any time with
   `sudo runuser -u motor-host -- motor-host show-enrollment /etc/motor-host/host.json --endpoint <public IPv4>:8443`.
   It refuses a config with `fake_broker_url`, an endpoint that is not a public
   IPv4 address with the listen port, and a TLS key that does not match the
   certificate.
5. Write `/etc/motor-host/capacity.json` and apply the jobs slice
   ([Host capacity](#host-capacity)), then provision tenant 1 (this boots a
   size base once and creates its disk):

   ```sh
   sudo python3 /srv/build/src/motor/script/tenant-provision/provision.py apply-jobs-slice
   sudo python3 /srv/build/src/motor/script/tenant-provision/provision.py --config /etc/motor-host/provision/tenant-1.json
   ```

   If first provisioning is interrupted after the initialized tenant home is
   installed, rerun the same command to finish publishing the tenant. If an
   interruption leaves a staging directory instead, provisioning names the
   directory and refuses to proceed. Check that nothing uses it before deleting
   it and retrying. Provisioning never deletes an interrupted disk and refuses
   an existing active tenant or a different request for an unpublished tenant.

   To change an existing tenant to a new image without recreating its disk, run
   the following command from the checkout at `/srv/build/src/motor`:

   ```sh
   sudo python3 /srv/build/src/motor/script/tenant-provision/provision.py switch-image tenant-1 <image-version>
   ```

   `switch-image` takes the shared `/var/lib/motor-vm/provision.lock` and refuses
   unless both `motor-host.service` and `motor-vm-helper.service` are inactive; it
   does not stop or start either service. Stop them first with

   ```sh
   sudo systemctl stop motor-host.service motor-vm-helper.service
   ```

   Stopping the helper is the clean stop: it has each running tenant's guest
   drain, `sync -f /tenant` and freeze before it stops the VM, and only then
   exits. The guest refuses that while its runner has a job
   queued or running, so stop when the tenant is idle; a tenant that cannot be
   stopped cleanly is recorded as unclean and its next start runs the in-guest
   recovery check. `journalctl -u motor-vm-helper` shows `tenant tenant-1: clean
   stop took N ms` or the reason it was not clean. The stop can take up to
   `TimeoutStopSec` (1020 s for one tenant) when a stop or suspend is already in
   progress. The guest flush allows 10–300 s, scaled from `/proc/meminfo`'s
   `Dirty` plus `Writeback` at 64 MiB/s with 10 s overhead; freeze stays bounded
   at 10 s. The helper's 400 s prepare budget includes the relay and drain,
   inside the host's 600 s stop/suspend reply deadline. Suspend shares a
   540 s budget between prepare, pause and memory-image creation, reserving
   60 s for durable metadata and cleanup. Add 420 s to the service stop bound
   for each further running tenant. If the tenant's last stop was not clean,
   `switch-image` prints a warning saying so.
   It verifies the image with the hosted
   image inventory command, builds the tenant's size-specific base if needed,
   and updates the helper registry and `/etc/motor-host/provision/tenant-1.json`
   together. It also raises `memory_headroom_mib` in both records to the minimum
   `max(2048, ceil(guest_ram_mib * 3 / 100))` MiB, preserving any larger value,
   and checks whole-host fit before building a base or publishing either record.
   This is the only sizing field `switch-image` may rewrite, including on a
   repeated switch to the same image. Old 512-MiB records must pass through this
   offline update (or `resize`) before starting the new helper: starts and
   `install.sh --check` refuse below-minimum values and name the remedy. The
   records remain the source of truth; no extra allowance is hidden at start.
   See the [headroom rationale](../script/tenant-provision/README.md) for the
   observed cgroup exhaustion and the limits of Firecracker's VMM-overhead figure.
   An image-mismatched suspend snapshot is moved to a timestamped
   sibling directory rather than deleted, and its new path is printed. The
   command prints the old and new image versions and an exact rollback command.
   A repeated switch to the same image is safe. `install.sh --check` checks the
   installed record as it is, image included (see step 6). The
   command never starts the host; run the existing `install.sh --start` only
   after `install.sh --check` and a review of its results.

   For an upgrade from below-minimum headroom, use this order: stop both motor
   services, run `switch-image` from the new checkout, run `install.sh --build`,
   run `install.sh --check`, then run `install.sh --start`. Resolve any capacity
   shortfall before the switch. `--build` installs files but does not start or
   restart either motor service, and cannot be combined with `--start`. Running
   it before the record update fails strict tenant validation after binaries
   may already have been replaced; keeping the services stopped avoids starting
   the new helper with the old limit.

   To change a tenant's size (vCPUs, cpuset, RAM, disk, `max_weight`,
   `idle_suspend_s`), use `provision.py resize` with both services stopped; it
   is an offline, journaled operation described in
   [`script/tenant-provision/README.md`](../script/tenant-provision/README.md#offline-resize).

   If `switch-image` refuses with `provisioning record and helper registry
   image versions differ`, the image was changed outside `switch-image`. The
   registry is what the helper boots. When every other field agrees, adopt its
   image into the provisioning record, then switch:

   ```sh
   sudo python3 /srv/build/src/motor/script/tenant-provision/provision.py repair-from-registry tenant-1
   ```

   It prints `<record>: image_version <old> -> <registry image> (from
   <registry>); no other field changed`, or that nothing changed. It refuses,
   changing nothing, if the registry's image is missing or fails the inventory
   check, or if any other field differs. A hand edit of the record is not a
   substitute: `install.sh --check` requires the record and the helper registry
   to agree on every field, so a record edited alone fails the check.

6. Verify without changing anything. `--check`, `--start` and `--stop` read
   the host id, subject and port from the installed configs, and check the
   installed tenant record as it is, not against the checkout template:
   `provision.py`'s own record validation; the record and the helper registry
   agree on every field; `/etc/motor-vm-helper.json` equals the render from the
   record (its slot CPUs come from the record's cpuset); every CPU in the cpuset
   is online and, when a Windows VM is budgeted, the cpuset avoids its reserved
   CPUs; `capacity.json`, the
   memory fit and the jobs slice's live `MemoryMax`; and that no `resize.json`
   exists. A resized record therefore passes and is never reset. A reinstall
   (`--build` or install mode) keeps an installed record's sizing and image
   and refuses `--tenant-disk-quota-gib`; the template applies only to a first
   install:

   ```sh
   sudo script/hosted-host/install.sh --checkout /srv/build/src/motor --check
   ```

7. Only after the broker operator confirms the registration, start the host.
   The broker places leases on the host from its first signed heartbeat, so
   this is the step that puts the host into service:

   ```sh
   sudo script/hosted-host/install.sh --checkout /srv/build/src/motor --start
   ```

   `--start` runs every `--check` check and stops if any fails. It also refuses
   while `tenants.json` has no tenant. Then it opens the firewall exception,
   enables and starts the helper, waits for its socket, and enables and starts
   `motor-host`. Watch it with `journalctl -fu motor-host`. Only `--start`
   enables the units, because an enabled unit would start on the next reboot
   and make the host placeable.

## Lost jobs and tenant VM restarts

If a started job exceeds its runtime cap without a terminal result, the host
requests a hard cancel after 30 seconds. At five minutes past the cap, it sends
another hard cancel and asks the guest runner for that job's status over the
existing tenant control channel. The confirmation window is 30 seconds from
the lost point, covering cancel delivery and status checks. While the job is
still stopping, the host re-asks about every two seconds rather than treating
the first running reply as a reason to restart.

A terminal record marked `execution_ended`, or a named systemd unit confirmed
gone, proves execution ended even if the result never reached the host. The host
settles the lease as lost without restarting the VM, so other jobs continue and
the server can accept new work within its normal allocation. The caller still
receives an unknown outcome and the lost job is still billed to its runtime cap;
guest status cannot change billing or raise the VM's host-side capacity limit.

If the guest reports the job still running after the hard cancel, or cannot
prove execution ended within the window, the host settles it as lost and stops
taking new jobs for that tenant. It restarts the VM once its other jobs end.
An absent job record alone is not proof. Older guest images that do not support
the status request follow this same restart fallback.

## Drain the host for an update

Normally, start a **bounded drain** from the checkout on the host:

```sh
sudo python3 script/hosted-host/hosted_host.py bounded-drain-host
sudo python3 script/hosted-host/hosted_host.py host-status
```

The host fixes `accept_until_ms` once, at the latest host-observed start time
plus runtime cap among unfinished leases. A lease that has not started counts
as now plus its full cap; the deadline is never earlier than now. The bound
survives a motor-host restart and repeated starts cannot extend it. Keep host
and broker clocks synchronized: the heartbeat deadline is Unix milliseconds on
the broker's clock.

While bounded, the broker still places short jobs that fit before the deadline,
including 300 seconds for token lifetime. The host independently refuses a Run
token if now plus its runtime cap exceeds the bound, using retryable `capacity`
so the client can request another placement. Attach remains available. A bounded
drain does not cancel work or force-stop a job at the deadline.

When no unfinished lease remains, the host atomically clears the bound and sets
the durable full drain. **Wait for `host-status` to show `draining: true` and
`active_leases: 0`**, then obtain a fresh broker acknowledgement before swapping:

```sh
sudo python3 script/hosted-host/hosted_host.py drain-host --timeout 120
```

As a fallback, run `drain-host` immediately to hard-drain placement instead of
waiting for bounded acceptance. It clears any bound and sets the durable full
drain without cancelling existing jobs. This fallback can leave the server idle
beside its longest-running job. In either case, `drain-host` waits until the broker echoes
`draining: true` in a heartbeat reply received strictly after the set. A timeout
exits nonzero, leaves the drain set, and stops the update: do not switch binaries
without that acknowledgement. Inspect the local state and latest reply with:

```sh
sudo python3 script/hosted-host/hosted_host.py host-status
```

`accept_until_ms` is the fixed bound, or null when not bounded. `draining` is what
the host sends; `broker_draining` is the latest valid heartbeat
reply's echo, and `broker_heartbeat_at_ms` is its receipt time in Unix milliseconds
(null before a reply in the current host process). The drain survives motor-host
and helper restarts. Full drain does not refuse local admission, so binding
canaries remain possible after the swap. Starting a bounded drain on a fully
drained host is a reported no-op, not an undrain.

To abandon a bounded drain before it becomes a full drain:

```sh
sudo python3 script/hosted-host/hosted_host.py cancel-bounded-drain-host
```

Cancellation removes the bound and normal placement resumes on the next accepted
heartbeat. Once fully drained, cancellation is a reported no-op: use
`undrain-host` explicitly instead. It must not accidentally clear an operator's
hard drain.

After the echo, wait for all existing leases to end, checking each tenant's normal
admin `status` for queued and running jobs. Then stop the services, switch the
binaries or tenant image, and run the existing `--check` and `--start` procedure
above. Keep the host draining through the restart and run a canary lease with
`placement_hint.host` set to the host's id. That explicit host hint remains binding
while draining; ordinary fleet placement skips the host. Only after the canary
succeeds, clear the drain:

```sh
sudo python3 script/hosted-host/hosted_host.py undrain-host
```

Clearing takes effect at the broker on the next accepted heartbeat. If the canary
or update fails, leave the drain set while investigating or rolling back. A binary
older than bounded drain may not read the new journal value: stop motor-host and
use the newer binary's `motor-host export-journal <journal-directory>` before
replacing it. A binary older than host self-drain ignores the drain field, so
coordinate placement with the broker before rolling back to such a version.

## Roll back

Ask the broker operator to stop placing on the host, then:

```sh
sudo script/hosted-host/install.sh --checkout /srv/build/src/motor --stop
```

`--stop` disables and stops `motor-host` first, so it sends no further
heartbeat. It then disables and stops the helper, which stops the tenant VM
cleanly, as described for `switch-image` above; the disk is kept. If the stop
was not clean, the next start runs the in-guest recovery checks. It
deletes the `<port>/tcp ... # motor-host-agent` firewall rule and checks that
the server is back to SSH only (`inbound policy: SSH only`). It keeps the keys,
journal, configs and tenant disk; never delete a tenant disk or the journal as
part of a rollback.

To return to service, run `--check`, then `--start`.

### Per-job mode rollback

`motor-host` refuses to start in tenant mode while its journal holds per-job
state, so the return to tenant mode described here does not start on such a host.
A binary rollback within per-job mode is not affected.

Before rolling `motor-host` back to a version without the durable workspace
`forked` marker, ensure no disk still has `forked` set without a finished job.
An older host boots such a disk without the guest's forked flag, so the guest
could replay the donor's job history and reports. The marker clears only after
a job that reached runner hello ends; a cancelled or failed boot does not clear it.

Rollback from per-job mode keeps placement drained throughout: select tenant
mode, restart using the retained tenant disks and complete their recovery, and
install the helper's **current** remote-cache credential sets into the tenant
VMs before placement resumes. Per-job workspace disks are discarded by the
rollback path, not mounted on the host. Keep the tenant disks, keys and journal.
The tenant disk's saved cache keys are not authoritative: a key rotation made
while using job VMs must not resurrect a superseded read or write key. If any
credential install fails, leave the host drained and fix the install before
resuming placement.

The implemented tenant rollback path discards saved tenant snapshots, wakes and
recovers each tenant, then calls the helper's `install_tenant_cache` with only
tenant and account identities. That operation installs the helper's current
read/write set through the guest control channel. The pending rollback marker
and drain survive failures and restarts; completing all installs clears only
the pending marker, never the operator's drain. Tests:
`rotate_then_rollback_installs_all_current_sets_before_undrain`,
`failed_rollback_install_and_restart_keep_placement_fenced`
(`crates/motor-host/tests/it/rollback.rs`), and the root-only
`isolated_rotate_then_rollback_delivers_current_read_and_write_sets`
(`crates/motor-vm-helper/src/linux/cache/tests.rs`). Use the
[drained mode-switch procedure](#switch-a-drained-host-between-modes); it restarts
into this same rollback path and never clears the drain automatically.

### Recovery timeouts

After an unclean stop, disk recovery uses the VM's full configured CPU quota
before any job can start. The checks share a recovery budget within the host's
attach deadline; guest logs record each step's duration, including Git checks.
Recovery CPU is not charged to tenant jobs.

Two consecutive recovery timeouts latch `tenant_recovery_stuck` in motor-host.
The host log includes the step, elapsed milliseconds and attempt count. The
tenant's admin `status` reply reports `error: "tenant_recovery_stuck"` and
`health.tenant_recovery_stuck` with `step`, `elapsed_ms`, `attempts` and `stuck`.
The tenant advertises zero capacity and further wakes are refused as
`host_full`; automatic retries stop. Other tenants are not affected.

Inspect the guest recovery journal and host storage and CPU configuration,
then fix the cause before explicitly restarting `motor-host.service` to clear
the in-memory latch and allow another recovery attempt. A host restart resets
the timeout count; it does not mark the disk recovered. Keep the tenant disk
and journal. Never wipe the disk to clear a recovery timeout.

## Read the tenant runner's log

The tenant runner logs inside the VM, where there is no SSH or exec. The
host reads its journal through the read-only `diagnostics` operation on
`motor-host`'s admin socket, which the guest answers on port 54. For a time
window, optionally narrowed to one job:

```sh
sudo python3 /srv/build/src/motor/script/hosted-host/hosted_host.py runner-log \
  --tenant tenant-1 --since 2026-10-23T14:00:00Z --until 2026-10-23T14:05:00Z \
  --job <job id>
```

In per-job mode, use the execution's job id for `--tenant` (and the same id for
`--job`, if supplied). The local admin socket also accepts `status` and `cancel`
for that execution; `cancel.job_id` must match it. Only `status`, `cancel`, and
`diagnostics` are forwarded to a job VM; tenant lifecycle and provisioning
operations remain refused.

`--since` and `--until` take Unix seconds or ISO 8601 (UTC when no zone is
given); `--job` keeps only entries naming that job id. The guest returns at
most 1000 entries and ends the output with a `# truncated` line when the window
held more. It redacts every line to the runner's own fixed messages with their
labels, counters and job ids. For a job stream these are
`runner_channel_closed` (one each for the read and write sides: `reason`,
`error_kind`, the last `frame_type` and `seq`), `operation_refused` (the
refused frame's type), `runner job stream refused frame`,
`tenant frame read failed` and `tenant_job_stream_ended`. Other text appears
as `[message omitted]`. On the host side, `motor-host` logs `relay_finished`
and, when the guest closed its input first, `guest_input_closed`.

The guest journal is in the VM's memory. It survives suspend and restore but
not a fresh start of the VM. The window and job filter need this change in
both `motor-host` (which forwards the request) and the guest image (which
answers it); an older guest returns only its last 64 entries, whatever the
window, with the job-stream lines omitted.

## Remove a departed customer's tenant

The public privacy page promises that a departed customer's tenant VM disk is
deleted within 30 days of the account closing. Removal is two steps: the
tenant's data is first moved into a root-only quarantine folder,
`/var/lib/motor-vm/removed/<tenant>-<unix seconds>/`, and `motor-vm-helper`
deletes each such folder 7 days after the removal (an hourly purge;
`QUARANTINE_S` in `crates/motor-vm-helper/src/removal.rs`). The folder holds
the tenant home (`home/`: disk, generation, suspend snapshot, set-aside
`suspend.stale-*` snapshots, stop markers) and copies of its records
(`records/registry.json`, `records/provision.json`, `records/binding.json`).
The shared size base under the image is not per tenant and is kept.

**Automatic.** The broker lists closed accounts in its heartbeat reply as
`closed_subjects`. It lists open deletion orders first,
even for accounts the host never held, then other closed accounts with a warm
entry or a running job on the host. Closure is permanent. A reply without the
member closes nothing. The broker refuses the closed account's new leases
(403 `account_closed`), while its placed jobs run to their end.

A per-job host reports a deleted account in `closed_gone` only after all its
running jobs, checkout disks, warm copies and retained job output are gone.
It repeats the report while the broker still lists the account. After a host
restart, it first waits for a new heartbeat reply listing the account.
A host in shared-tenant VM mode cannot verify its historical disk inventory
or quarantine purge. After checking its disks are gone, record its wipe with
the broker.

When replacing a server's hardware, register a new host ID. Retire the old ID
only after checking its disks are gone and record the wipe. Retirement alone
does not answer an erasure order: the broker needs an answer from every
placement server not marked wiped.

**Shared-tenant VM mode.** motor-host maps each subject to a
tenant only through its binding map (`/etc/motor-host/tenants.json`), records
the closure in its journal and rejects new jobs for the account with `auth`. It
only schedules removal for tenants with a matching binding. Once the tenant
has no open lease or connection and its last job ended at least 24 hours ago
(the runner's result retention), motor-host stops the VM cleanly and asks the
helper to `remove_tenant`. The helper takes the tenant name only: it reads the tenant's
own registry entry, refuses an unknown tenant or a VM that is still running,
reconciles the firewall over the remaining tenants (dropping the tenant's nft
chains, counter and UFW route grant), deletes its tap, drops its binding,
provisioning record and registry entry, and moves its home into quarantine.
A failed removal is retried with backoff from one minute to six hours. Once 7
days have passed since the closure with the tenant still present,
`tenant_removal_overdue` is logged once as an error, and each later failed
attempt logs `tenant_removal_failed_overdue` as an error.
Logs: `tenant_account_closed`, `tenant_removed` (with the quarantine folder).

**One VM per job.** The host records every reported closure and refuses new
`Run` claims for the account. A running job goes on to its end, and its client
may stay connected or reconnect while it runs. Once every lease of the account
has ended, every execution of the account has ended, and no client connection
or connection setup for one of its jobs is open, the host deletes the account's
checkout disks, warm copies and retained replay output at once; nothing is kept
for a later fetch. A client that stays connected holds the deletion back for at
most an hour after its job ended. (For accounts that are not closed, finished job results stay
fetchable for 24 hours as before.) The host stops advertising deleted disks as
warm. Attached, queued, or recovering disks wait until idle. Quarantined disks
are also deleted. Deleted disks do not go into quarantine. Failed deletions use
the same retry backoff as tenant removal (one minute doubling to six hours).
A removal still pending 24 hours after the closure logs `tenant_removal_overdue`
once as an error, and each later failed attempt logs `tenant_removal_failed_overdue`
as an error (shared tenants keep their 7-day limit). Ordinary low-disk eviction
still runs independently.

**By hand.** With both services stopped, as for `switch-image`:

```sh
sudo systemctl stop motor-host.service motor-vm-helper.service
sudo python3 script/tenant-provision/provision.py remove-tenant <tenant> --dry-run
sudo python3 script/tenant-provision/provision.py remove-tenant <tenant>
sudo systemctl start motor-vm-helper.service motor-host.service
```

`--dry-run` lists every file, record, binding and network object it would
remove and changes nothing. `remove-tenant` refuses while either service is
active (no VM can run with the helper stopped, and no lease or session exists
with motor-host stopped), holds the provision lock, quarantines exactly what
the helper's removal does (`script/tenant-provision/removal-layout.json` pins
both) and deletes the tap. The helper's startup reconciliation then drops the
firewall exemption and UFW route grant, because it keeps only registered
tenants. `--purge-now` deletes at once instead of quarantining. Other tenants
are untouched.

**Undo, within the 7 days.** With both services stopped, move
`removed/<tenant>-<time>/home` back to `/var/lib/motor-vm/tenants/<tenant>`,
copy `records/registry.json` to `/etc/motor-vm-helper/tenants/<tenant>.json`
(mode 644) and `records/provision.json` to
`/etc/motor-host/provision/<tenant>.json`, add the entry in
`records/binding.json` back to `/etc/motor-host/tenants.json`, then start the
services; the helper recreates the tap and firewall rules on the tenant's next
start. A tenant whose account is still closed at the broker is removed again,
so undo only a removal made in error. To re-provision instead, run
`provision.py --config` with the saved provisioning record after moving the
old home aside.

## Upgrading a helper that predates the clean stop

A helper built before the clean service stop dies on SIGTERM and wrote no
`running.json` marker, so the restart onto the new one cuts a running tenant's
power and nothing detects it. Before restarting it, check for a running tenant
VM with `pgrep -af 'firecracker.*--id tenant-'`. If one is listed, either wait
until the tenant is suspended (the process is gone), or record the stop as
unclean first so the next start runs the in-guest recovery check:

```sh
echo '{}' | sudo tee /var/lib/motor-vm/tenants/tenant-1/running.json
```

Do not write the marker for a tenant that is not running: it discards the
suspend snapshot and runs recovery for nothing.
