# Provision a hosted host

Remote Builds asks the broker for a lease and connects over TLS to the selected
host. On Linux, the unprivileged motor-host agent admits jobs and the root
motor-vm-helper starts one Firecracker VM per job. On macOS and Windows the
runner on the host owns the VM lifecycle. Each installer prints the facts the
broker operator needs for enrollment.

## Local-runner mode

In `mode: "local_runner"`, `motor-host` authenticates broker leases and relays
jobs to a `motor-runner` on the same machine. The runner owns the VM lifecycle;
`motor-host` does not use the VM helper. The required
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

## Linux host measurements

`motor-host` includes the latest CPU, memory and disk sample in a signed
heartbeat at most once a minute. It does not send the same sample to `/metrics`
or store it for retry. A missing, invalid or oversized sample does not stop
the heartbeat or a usage report. The broker can discard a sample and still
accept the heartbeat, so a successful heartbeat alone does not confirm that
the measurements arrived.

Before upgrading a Linux host, check that its broker accepts the optional
`metrics` member. The sample must fit in 16 KiB and the whole heartbeat in
64 KiB. See the [broker contract](../crates/motor-lease/contracts/cloud/runners-contract.md).

## Linux job VM provisioning

Pass the registered host ID to the installer. Keep it and other host-specific
configuration in the installed files, not in the repository.

Everything here runs **on the server**, as `ubuntu` with `sudo`, from the
checkout at `/srv/build/src/motor` (cloned directly on a fresh host, or maintained
by `script/runner/sync.sh` on the build server).

## Fresh host preparation

Use a dedicated Ubuntu x86_64 host with KVM, cgroup v2 and systemd 254 or newer.
Hosted jobs get their tools and isolation from the Linux job image. Do not
install the operator's separate test runner on a dedicated hosted server.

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
   Formatting is destructive: verify the disk is unused first. Install and
   activate the private storage view using [linux-microvm.md](linux-microvm.md#install).
   The source directory /srv/build/vm must be root-owned, mode 0755;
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

5. Build and verify a Linux job image using the [image recipe](../script/tenant-image/README.md#operator-build).
   Record the source commit and staged generation. The host cannot serve jobs
   until the generation is published and selected.

6. Write capacity.json and apply the jobs slice as described under
   [Host capacity](#host-capacity).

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

   This activates only the outbound-network policy unit. It adds no inbound
   exception and does not start the agent or VM helper. On an existing host,
   drain and stop the services before changing the uplink; pass the existing
   configured interface and address if the network policy is not changing.

8. Make the services wait for a set clock. Time limits, bills and token checks use
   it. Both units are ordered after `time-sync.target`, but systemd reaches that
   target at once unless a service holds it back. Switch on the one that belongs to
   the server's time service:

   ```sh
   # systemd-timesyncd
   sudo systemctl enable systemd-timesyncd.service systemd-time-wait-sync.service
   # chrony
   sudo systemctl enable chrony.service chrony-wait.service
   ```

   Use only one of the two. After the next restart of the server,
   `systemctl status time-sync.target` shows when the target was reached, and
   `timedatectl` must say `System clock synchronized: yes`. With `systemd-timesyncd`,
   a server that reaches no time server doesn't start its services until it does.
   `chrony-wait` gives up after some minutes and lets them start.

## What gets installed

The installer writes the root-owned host config at /etc/motor-host/host.json,
helper config at /etc/motor-vm-helper.json, and network settings at
/etc/motor-network.json. The two services run as motor-host and root respectively.
The host keys and journal stay under /etc/motor-host/keys and /var/lib/motor-host.
Only explicit --start opens the agent port and puts the host into service.

## Host capacity

Place a root-owned, non-group/world-writable /etc/motor-host/capacity.json on
its real path, not through a symlink. Supply these six nonnegative integers
in bytes: windows_vm_bytes, host_reserve_bytes, jobs_min_bytes,
storage_margin_bytes, growth_allowance_bytes and tenant_memory_reserve_bytes.
Use zero Windows memory on a dedicated Linux host and a positive jobs_min_bytes.

From the installed checkout run:

    sudo python3 script/hosted-host/hosted_host.py apply-jobs-slice

This writes /etc/systemd/system/motor-jobs.slice.d/50-capacity.conf and reloads
systemd. MemoryMax is jobs_min_bytes plus windows_vm_bytes. MemoryHigh is
MemoryMax minus one sixth, rounded down before subtraction. The command
refuses if the limits do not fit measured MemTotal or current slice usage
already exceeds the proposed MemoryHigh. The installer checks the file and
live limit without changing them.

## Per-job mode settings

Set mode to per_job. Startup requires a configured helper and an active,
published and verified job image generation. Every field of per_job is required
and has no default. Supply the complete settings object using
--per-job-settings /path/to/per-job.json. The installer checks it with
motor-host check-config before installing binaries or configs. On --check and
--start it reads the installed settings.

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
| `critical_free_mib` | MiB | Free job-VM memory at or below which a pressure episode stops the running VM furthest above its [memory share](#the-memory-share-of-a-build) plus `per_vm_overhead_mib` at once, instead of waiting `reclaim_timeout_ms` for its balloon to reclaim. When every VM is within its share, it stops one of them, because admission overcommits memory and all of them would stand still: the latest started one that holds at least this much RAM, or else the one that holds the most. A VM that runs alone is not stopped. Above this level a VM within its share is never stopped. It must be greater than 0 and less than `host_reserve_mib`. |
| `boot_reserve_mib` | MiB | Added to each job's stated memory debit until its runner answers hello, including queued jobs. |
| `per_vm_overhead_mib` | MiB | Added to the memory share when computing a VM's positive resident-RAM overage. |
| `unused_memory_hold_percent` | percent (0–100) | Share of each running job's unused stated memory that admission keeps back. |
| `reclaim_timeout_ms` | milliseconds | Wait after balloon inflation before rechecking pressure and possibly stopping that VM. |
| `hysteresis_mib` | MiB | Available memory above the reserve at both limits needed to deflate balloons. |
| `workspace_disk_cap_bytes` | bytes | Sparse workspace-disk size cap, enforced by the helper. Raising it grows each existing checkout disk to the new cap the next time a job claims it (the helper extends the file, the guest grows its filesystem at boot); lowering it never shrinks a disk. A helper older than this rule refuses a grown disk, so roll the helper back only with the cap unchanged. |
| `workspace_growth_reservation_bytes` | bytes | Maximum physical growth reserved per active checkout disk (attached, queued or recovering), capped at the disk's remaining growth. Must be positive, no greater than `workspace_disk_cap_bytes`, and a multiple of 4096. A job growing beyond this reservation consumes the storage threshold margin rather than reserving its entire disk cap in advance; the disk cap and storage admission threshold still apply. |
| `boot_deadline_ms` | milliseconds | Bound from boot start to runner hello, excluding disk recovery. |
| `recovery_timeout_ms` | milliseconds | Bound from recovery VM start. After it expires the check gets one second try with twice the time, but the guest never takes more than 590 seconds. Then the workspace disk is deleted. |
| `exit_evidence_bound_ms` | milliseconds | Maximum wait from discovering a gone VMM for durable exit/OOM evidence. |
| `teardown_timeout_ms` | milliseconds | Bound on failed guest-channel teardown before the VM is stopped. |

First-account toolchain copies run before the boot clock under a [separate preparation deadline](../crates/motor-host/README.md#account-image-preparation).

Per-job startup verifies the published image hashes before binding the admin
socket. The scan can take tens of seconds for large images; a missing admin
socket during that interval does not by itself mean startup is hung.

#### The memory share of a build

When a server runs short of memory, it first stops the build that is furthest over
its share. The share is the memory that the build named, but at least 2 GiB per
vCPU, or the largest build the server takes if that is less. A build that names
nothing reserves less than that, 12 GiB instead of 16 with 8 vCPUs, so that more
builds fit. It isn't stopped any earlier for it.

So a build that names a size between the two defaults also counts as over its share
only from the larger one: with 4 vCPUs 6 and 7 GiB count as 8, with 8 vCPUs 12 to 15
as 16, with 16 vCPUs 24 to 31 as 32. The server works the share out from the build's
own memory limit, because the job token doesn't say what was named. Tests:
`the_memory_share_is_the_one_from_before_the_smaller_default` and
`a_build_that_named_no_memory_is_not_stopped_for_its_smaller_reservation`
(`crates/motor-host/src/server/job/tests/balloon_tests.rs`).

### Per-job exit evidence and workspace recovery

The exit-evidence clock starts when the host first observes that a VMM is gone,
not when the guest requests its normal reboot. A missing receipt at
`exit_evidence_bound_ms` settles an otherwise unknown result as lost and
quarantines the workspace. The host calls the helper's `stop_job` before
detaching that disk: an exited VMM and an acknowledged exit receipt do not by
themselves release the helper's disk ownership. Before starting, recovery also
asks the helper to release each finished job of that disk whose own record
doesn't prove the release, including records left by an older host. It never
stops an unrelated holder to force a disk available. Recovery talks to the
helper on a thread of its own, one per disk, so a slow answer delays neither the
host's other periodic work nor another disk. A slow stop of one job's VM doesn't
hold up another job either.
Failed helper stops on the evidence-gap path retry and warn at most once every
five seconds per job; this retry timer is process-local and resets on restart.
The evidence-bound terminal is published to replay and an attached caller in
the gap's tick even if helper cleanup fails. The execution remains unended and
the disk stays attached until the helper stop succeeds; result delivery does
not authorize workspace recovery or disk reuse.

Recovery deletes a disk at once only if its guest reports that even the last resort,
reformatting it, has failed. Other outcomes don't prove that the disk is broken:

- **The check failed otherwise:** the helper refuses the start, the VM is gone, for
  example because the server went down, the connection is lost, or another command in
  the guest fails. The check starts again in a new VM after 10, 30 and 90 seconds.
- **The time ran out:** the check starts once more with twice `recovery_timeout_ms`.
  This second try runs alone: it waits for the checks of other disks, and no other
  check starts until its VM is gone.

If the last of these tries gives no result either, the disk is deleted and the next
build of that checkout starts cold. After a restart, `motor-host` first asks a
recovery VM that still runs. Only if it doesn't answer within 10 seconds, or within
the time it has left, its time counts as over. Tests:
`crates/motor-host/src/server/job/tests/recovery_tests.rs`.

Failed cleanup retries at most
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
helper lock; their handshake has a two-second total budget, so a normal guest
reboot doesn't delay exit collection. Missing final OOM evidence remains unknown, never zero;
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

For an internal failure before Run delivery, once boot has started the
connection handler answers the live caller with `lease_refused`; before boot,
the stored terminal answers it. A later reattach still receives the unchanged
durable terminal.

#### The billing window

The initial deadline for reporting usage is the expiry of the newest Run token
plus the command's time limit and 10 minutes. A heartbeat reply can confirm a
later deadline for a job listed as `admitted` or `started`. The host saves the
latest confirmed deadline across restarts. A missing or older reply cannot
shorten it. No extension may exceed token expiry plus the command's time limit
and two hours. A job waiting for a checkout or VM is still `reserved` and gets
no extension.

When the broker settles a job as lost, it refuses later usage reports. The host
keeps a minute for reporting and does not increase the command's own time limit:

- **Before the Run is passed to the VM,** there must be enough time to boot, run for
  the full limit and report within a minute.
- **While the upload runs,** a job is given up once a minute, or a tenth of its time
  limit if that is more, can no longer be left for it, however well the upload goes
  on. The host then passes on no more of the upload, so the runner can't have started
  the command.
- **After the upload,** only the runner knows whether the command has started. A
  start always counts, however late it is reported. The job's deadline is then its
  own time limit or the end of the window less one minute, whichever comes first. If
  the window cut the limit short and the job runs into it, its detail says so: "its
  time limit was shortened to N minutes, because it waited or uploaded for M minutes
  before it started". A job without a reported start is stopped at the same moment
  and ends as unknown, because its command may have run.

A job that is given up before its upload is complete ends as `refused_before_start` /
`transfer_interrupted` with `ran: none` and no usage, and ck-motor books it again up
to two times. The detail names the time that the upload took or the job waited.

The host also stops a job that the broker lists as `ignored` in its heartbeat reply,
because it has settled the job or placed it elsewhere (`job_disowned_by_broker`).
Such a job never runs here again: it gets no VM, its Run token is refused, and it is
stopped even if its command starts just then. Its output can still be fetched with an
attach token. A job that the broker revoked refuses every connection, also after the
revocation has expired.
Tests: `crates/motor-host/src/server/job/tests/deadline_tests.rs`.

#### When the host was down as a job ended

`motor-host` stores at least every 15 seconds that it is alive. At its start it
notes the last of those moments for every job that it finds undecided. If such a job
has ended and the host hasn't seen it running since, that moment is the end on the
bill. It doesn't matter whether its VM is gone, the helper reports its exit, or the
guest's result or lifecycle report comes first. The run time that the guest reports
is never used for the bill. A job whose start the host didn't see costs nothing.

The note survives further restarts. It goes when the guest's lifecycle reports show
that the job hasn't ended yet. From then on, its end is billed as the host sees it, as
usual. Tests:
`crates/motor-host/src/server/job/tests/settlement_tests.rs`.

#### After the result

Once `motor-host` has stored a job's result, the guest ends its VM by itself: it
finishes its reports, stops its services and unmounts its disks. It has 12 minutes
for that, which is longer than those steps can take together. The job's own time
limit no longer matters then. A VM that is still there is stopped hard, with
`job_vm_did_not_end` in the log. The result and the bill don't change, and the
checkout disk is checked before its next job, as after any interrupted job. If
`motor-host` restarts in between, the 12 minutes start again.

### Helper job VM settings

Supply the job_vms object with --job-vm-settings /path/to/job-vms.json on a
fresh install. It must specify uid_base, uid_count, memory_max_bytes and
workspace_disk_max_bytes. Use an unused UID range, the host's actual memory
budget, and a positive, sector-aligned workspace maximum at least as large as
workspace_disk_cap_bytes. On reinstall, omit the option to keep the installed
job VM settings. The helper validates the staged configuration with its
read-only check-config command before installation.

The optional job_vms.fixed_path_repositories map is keyed by acct:<ULID> or
org:<ULID>. Each value lists distinct absolute repository roots without
whitespace, or ["*"] alone. A missing map, missing account, or empty list
leaves fixed paths off. The root-owned helper chooses policy for the job's
account; recovery VMs receive none. Lists must fit the guest boot command line.

### Publish the first image

With motor-host stopped, start the helper and run both commands as the
motor-host account, which is authorized on the helper socket:

    sudo systemctl start motor-vm-helper.service
    sudo -u motor-host python3 script/hosted-host/hosted_host.py publish-initial-job-images GENERATION
    sudo -u motor-host /usr/local/bin/motor-host select-job-images /etc/motor-host/host.json GENERATION

The helper verifies the staged artifacts and publishes read-only, hash-pinned
files. Selection takes the exclusive journal lease and refuses an unknown or
unverified generation. It cannot replace an established active generation.
Use the running publication procedure below for subsequent image rollouts.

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

   Publishing takes minutes, because the helper copies the image and then once
   more for each account. Builds start and end as usual meanwhile, on the
   previous image. The host deletes that image within seconds of its last use.
   The staged files under `job-image-staging` stay for the current image and for
   the one before it, several gigabytes each. Each publication deletes those of
   older images.

### Going back to the previous job image

Publish the previous generation again with the command of step 4 above:

```sh
sudo env PYTHONPATH="$PWD/script/hosted-host" python3 - PREVIOUS_GENERATION <<'EOF'
import sys
from hosted_host import admin_exchange, render_json
reply = admin_exchange({"op": "publish_job_images", "generation": sys.argv[1]}, timeout=3600)
print(render_json(reply), end="")
sys.exit(0 if reply.get("ok") is True else 1)
EOF
```

No drain is needed. The replaced image becomes the previous one, so the same
command also leads forward again. Running jobs keep the image they started with.

This needs the staged files of that generation, unchanged. The host refuses a
name whose content differs from what was published under it. The files of an
image older than the previous one are deleted; put them back from a copy first:
`sudo ls /var/lib/motor-vm/job-image-staging` shows what is there. `motor-host`
and `motor-vm-helper` both need this version. With an older `motor-host`, a
removed generation can't be published again under its name. Tests: `the_previous_image_can_be_published_again_until_a_third_one_replaces_it`
and `going_back_to_an_image_that_jobs_still_use_leaves_it_to_them`
(`crates/motor-host/src/server/job/tests/startup_tests.rs`).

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

### How long unused checkouts stay

A checkout disk that no job has used for 30 days is deleted, with the source, the
Git history and the build caches on it. Source that nobody builds any more
shouldn't stay on a server. A shortage of space can delete an idle disk earlier.
The next job of that worktree starts on a new disk.

- A disk that a job uses or waits for, that is being recovered or copied, stays.
- Only time counts in which motor-host was running. A server that was off for a
  week keeps its disks a week longer, and a clock that jumps ahead deletes
  nothing: `unused_disk_clock_corrected` logs the time that was left out. A last
  use that is unknown or lies in the future counts from now on.
- At most two disks go every ten seconds. Each one logs
  `unused_workspace_disk_deleted` with its age in `unused_days`. If a deletion
  fails, `unused_workspace_disk_kept` is logged and it is tried again after an
  hour.

On a machine whose runner lives on between jobs, the runner deletes a repository
and everything made from it after the same 30 days. Neither time can be set.
Tests: `crates/motor-host/src/server/job/tests/unused_disk_tests.rs` and
`crates/motor-runner/src/tests/repository_retirement.rs`.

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
group or other permissions. The helper validates the schema, account subject,
store prefix and key generations.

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
for credential rules and tests.

### Claim log and rate comparison

The host logs one `run_claim` record per authenticated Run admission attempt,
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

### How long preparing a job took

After a job's command has started, or its preparation has failed, the host logs
one `tenant_setup_phase` line whose `phase` lists every step with its time, for
example:

```text
steps in ms: materialize=17600, restore workspace access=3012, populate workspace=8040, launch=350
```

`elapsed_ms` is the time from the start of the preparation until the command
ran. Steps are listed in the order they began. A step can contain others:
`materialize` contains everything except `launch`, so the times don't add up.
The line holds only fixed step names, never paths or project names. Test:
`all_steps_of_a_start_are_reported_once_in_one_phase_without_paths`
(`crates/motor-runner/src/setup_log.rs`).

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
2. Give the account's remote-cache set a write key with the
   [root credential command](#root-remote-cache-credential-command) and
   --write-key.
3. Configure the [helper's token check](#per-job-mode-the-helpers-check).
4. Before enabling job writes for a new bucket, use any S3 client to verify
   that a second PUT with `If-None-Match: *` on the same key is refused.
   Leave writes off if the bucket accepts the second PUT.
5. Ask the broker operator to enable the account's job write setting.

To turn writes off again, ask the broker operator to turn the setting off, so
new admissions are read-only. Jobs already admitted keep their decision, so
also set the [emergency write block](#set-or-clear-the-emergency-write-block)
or stop those jobs.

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

`motor-host` records the block in its journal, so it survives a restart. No
new admission may write while the block is set. From the moment a running job
VM's runner acknowledges the block, uploads still sending their body stop with
no partial object left. Fully sent uploads finish; reads are unaffected.

The reply is `{"ok": true, "blocked": ..., "not_acknowledged": [...]}`.
`not_acknowledged` names every runner that did not confirm, because it could
not be reached or is too old to know the operation. A runner too old to know
the block also ignores the claim, so its jobs are read-only anyway. For any
other runner listed, stop its write-enabled jobs. A job VM that boots with the
block set gets it before its job starts and is stopped if it has not
acknowledged after three attempts.

Tests:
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

The helper reads them at startup. The installer always writes `host_id` and
keeps an installed `jwks_url`. `host_id` alone allows no writes: a job also
needs the signed claim and a write key for its account. A helper without
`host_id` grants no writes and logs
`helper cache writes disabled: host_id is not configured` when it starts.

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
recreated. The helper also never makes a writable copy of such a disk: a new
checkout of a write-enabled job starts empty if there is no other disk to copy.
A write-enabled job VM can only create cache entries, not replace them.

Tests (`crates/motor-vm-helper/src/cache_write_tests.rs`):
`invalid_credentials_never_record_a_grant`,
`keys_supplied_by_host_cannot_authorize_and_requests_accept_only_raw_token`,
`missing_host_identity_and_failed_key_fetch_fail_closed`,
`verified_grant_retries_before_boot_but_cannot_be_rearmed_after_consumption`,
`verified_grant_binds_exact_job_subject_workspace_and_deny_flag`; and
`first_true_claim_sends_raw_token_before_lease_ok_even_if_helper_refuses`,
`reconnect_and_attach_never_send_a_grant_even_with_a_later_true_claim`
(`crates/motor-host/src/server/job/tests/cache_write_tests.rs`).

## The broker's signing keys

`motor-host` fetches the keys that sign job tokens at its start and every 10
minutes. After a failed fetch it tries again after 2 seconds, then 4, 8 and so on, up
to once a minute, until one succeeds. If the last good fetch is more than one hour old, it accepts no new jobs:
one of its keys may have been withdrawn since. It first tries once more, at most
once a minute, and then answers `lease_refused` / `capacity`, so that ck-motor asks
for another server. In the log the check is named `signing_keys_stale`. Meanwhile its
heartbeat says `healthy: false`, so the broker places no jobs here. The same holds
from the start until the first good fetch.

Attaching to a job that is already here works as long as its token can be checked with
the keys at hand. If not, it gets the same answer, and ck-motor asks again later.

A reply without a usable key counts as a failed fetch. An outage is logged once, as
`signing_keys_fetch_failed` with the reason, and its end as
`signing_keys_fetched_again`. `motor-vm-helper` uses the same hour when it
checks whether a job may write to the remote cache.
Tests: `crates/motor-host/tests/it/signing_keys.rs`.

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

## Install and start the host

Follow [Fresh host preparation](#fresh-host-preparation), then install from the
checkout on the host:

    sudo script/hosted-host/install.sh --checkout /srv/build/src/motor --build \
      --host-id HOST_ID --uplink IFACE --per-job-settings /absolute/per-job.json \
      --job-vm-settings /absolute/job-vms.json

Pass --public-ip when the host does not have exactly one global IPv4 address.
The default port is 8443. The installer shows config and unit changes for
approval, generates missing keys, and prints the broker enrollment facts.
It does not start services or open the port. Publish and select the first image
as described above and send the enrollment facts to the broker operator.
Then verify and start:

    sudo script/hosted-host/install.sh --checkout /srv/build/src/motor --check
    sudo script/hosted-host/install.sh --checkout /srv/build/src/motor --start

Verify a real job placed explicitly on this host, including returned files,
before enabling general broker placement.

## Drain the host for an update

First [prepare the update](#prepare-the-update) while the host still serves
jobs.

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

After the echo, wait until `host-status` shows `active_leases: 0`,
`active_job_vms: 0` and `active_recoveries: 0`. Then [install the
update](#install-the-update). Keep the host drained through the restart. Run a
canary lease with `placement_hint.host` set to the host ID; ordinary placement
still skips it. Clear the drain only after the canary succeeds:

```sh
sudo python3 script/hosted-host/hosted_host.py undrain-host
```

Clearing takes effect at the broker on the next accepted heartbeat. If the canary
or update fails, leave the drain set while investigating or rolling back. A binary
older than bounded drain may not read the new journal value: stop motor-host and
use the newer binary's `motor-host export-journal <journal-directory>` before
replacing it. A binary older than host self-drain ignores the drain field, so
coordinate placement with the broker before rolling back to such a version.

### Prepare the update

Most updates change only the two binaries. Then installing and going back both
need only the binaries.

Bring the checkout to the commit you want and build it. `MOTOR_BUILD_COMMIT`
puts the commit into both `--version` lines:

```sh
cd /srv/build/src/motor
if [ -f /srv/build/runner.env ]; then . /srv/build/runner.env; fi
command -v cargo >/dev/null || . "$HOME/.cargo/env"
MOTOR_BUILD_COMMIT="$(git rev-parse HEAD)" CARGO_TARGET_DIR=/srv/build/target \
  cargo build --release --locked -p motor-host -p motor-vm-helper
```

Then run these checks. They change nothing and need no drain:

```sh
sudo script/hosted-host/install.sh --checkout /srv/build/src/motor --check
sudo /srv/build/target/release/motor-host check-config /etc/motor-host/host.json
sudo /srv/build/target/release/motor-vm-helper check-config /etc/motor-vm-helper.json
```

The last two must print `settings valid`. `--check` compares the server with the
new checkout, so before the update it fails for each file that the update
replaces: `is different from this checkout`, `is missing`, or, for the two
settings files, `does not match the host settings`. If it names only the two
binaries, the update changes nothing else.

Fix every other `FAIL` before the drain, because it would also stop the start
after the update. Look for `host capacity or jobs slice` (see
[Host capacity](#host-capacity)) and `cannot render helper config`: the memory
of the job VMs plus both reserves in `capacity.json` must fit into the server.

### Install the update

With the host drained and empty, stop the services and install. The command
takes the server's own settings; leave out `--job-vm-settings` to keep those of
the job VMs:

```sh
cd /srv/build/src/motor
sudo script/hosted-host/install.sh --checkout "$PWD" --stop
settings=$(mktemp)
jq .per_job /etc/motor-host/host.json > "$settings"
sudo script/hosted-host/install.sh --checkout "$PWD" \
  --host-id "$(jq -r .host_id /etc/motor-host/host.json)" \
  --port "$(jq -r '.listen | split(":") | last' /etc/motor-host/host.json)" \
  --uplink "$(jq -r .uplink /etc/motor-vm-helper.json)" \
  --public-ip "$(jq -r .public_ipv4 /etc/motor-vm-helper.json)" \
  --per-job-settings "$settings"
```

It works in this order:

1. It checks the new settings files and stops if one is refused. Nothing is
   replaced before that.
2. It replaces both binaries without asking.
3. It replaces each settings file, host drop-in and unit that differs: it shows
   the difference and asks. Answer `y`; `--start` refuses a server where one was
   declined.
4. It runs `systemctl daemon-reload`. It starts nothing.

Keep this order if you do it by hand: both binaries, settings and units,
`daemon-reload`, restart. New binaries run with the old files, but old binaries
may refuse the new ones.

Each replaced file is kept next to the new one as `<file>.bak-<UTC time>`:

```sh
ls -l /usr/local/bin/motor-host.bak-* /usr/local/libexec/motor-vm-helper.bak-* \
  /etc/motor-host/host.json.bak-* /etc/motor-vm-helper.json.bak-* \
  /etc/systemd/system/motor-*.service.bak-*
```

Compare the versions. Both lines must end with the checkout's commit:

```sh
/usr/local/bin/motor-host --version
/usr/local/libexec/motor-vm-helper --version
git rev-parse HEAD
```

Then verify and start:

```sh
sudo script/hosted-host/install.sh --checkout "$PWD" --check
sudo systemctl reset-failed motor-vm-helper.service motor-host.service
sudo script/hosted-host/install.sh --checkout "$PWD" --start
```

`reset-failed` clears a unit that systemd gave up on after five quick failures;
otherwise it refuses every further start. An answer that a unit is not loaded is
fine: there was nothing to clear. The units of this version never give up:
a program that can't start is tried again every five seconds, so look at its
`journalctl` when a service doesn't come up. Older units still give up.

## Roll back

Ask the broker operator to stop placing on the host, then:

```sh
sudo script/hosted-host/install.sh --checkout /srv/build/src/motor --stop
```

--stop disables and stops motor-host first, then the helper, and removes the
agent's firewall rule. It keeps keys, journal, configs and checkout disks.
It doesn't end jobs: job VMs keep running and the next start takes them over. To
stop an empty host, first wait until `host-status` shows `active_job_vms: 0`.
To return to service, first run --check, then
`sudo systemctl reset-failed motor-vm-helper.service motor-host.service`, then
--start.

### Binary rollback

If the update replaced only the two binaries, only they go back. If it also
replaced a unit or a settings file, put back every file that it replaced, each
from its own `.bak-<UTC time>` copy of that update. An older version may refuse
to start with a newer unit or newer settings.

With the host drained and empty:

```sh
sudo systemctl stop motor-host.service motor-vm-helper.service
sudo cp -p /usr/local/bin/motor-host.bak-TIME /usr/local/bin/motor-host
sudo cp -p /usr/local/libexec/motor-vm-helper.bak-TIME /usr/local/libexec/motor-vm-helper
```

Only if the update replaced them:

```sh
sudo cp -p /etc/systemd/system/motor-vm-helper.service.bak-TIME /etc/systemd/system/motor-vm-helper.service
sudo cp -p /etc/systemd/system/motor-host.service.bak-TIME /etc/systemd/system/motor-host.service
sudo cp -p /etc/motor-host/host.json.bak-TIME /etc/motor-host/host.json
sudo cp -p /etc/motor-vm-helper.json.bak-TIME /etc/motor-vm-helper.json
sudo systemctl daemon-reload
```

Then compare both versions and start:

```sh
/usr/local/bin/motor-host --version
/usr/local/libexec/motor-vm-helper --version
sudo systemctl reset-failed motor-vm-helper.service motor-host.service
sudo systemctl start motor-vm-helper.service motor-host.service
systemctl is-active motor-vm-helper.service motor-host.service
```

If `install.sh --stop` ran before, the units are disabled and the port is
closed. Then use `systemctl enable --now` instead of `start`, and add the
[firewall rule](#firewall) again. `install.sh --check` and `--start` compare with
the checkout they run from, so use them only from the older version's checkout,
with that version built.

Before rolling `motor-host` back to a version without the durable workspace
`forked` marker, ensure no disk still has `forked` set without a finished job.
An older host boots such a disk without the guest's forked flag, so the guest
could replay the donor's job history and reports. The marker clears only after
a job that reached runner hello ends; a cancelled or failed boot does not clear it.

## Closed accounts

The broker lists closed accounts in its heartbeat reply as
`closed_subjects`. It lists open deletion orders first,
even for accounts the host never held, then other closed accounts with a warm
entry or a running job on the host. Closure is permanent. A reply without the
member closes nothing. The broker refuses the closed account's new leases
(403 `account_closed`), while its placed jobs run to their end.

A per-job host reports a deleted account in `closed_gone` only after all its
running jobs, checkout disks, warm copies and retained job output are gone.
It repeats the report while the broker still lists the account. After a host
restart, it first waits for a new heartbeat reply listing the account.

When replacing a server's hardware, register a new host ID. Retire the old ID
only after checking its disks are gone and record the wipe. Retirement alone
does not answer an erasure order: the broker needs an answer from every
placement server not marked wiped.

The host records every reported closure and refuses new
`Run` claims for the account. A running job goes on to its end, and its client
may stay connected or reconnect while it runs. Once every lease of the account
has ended, every execution of the account has ended, and no client connection
or connection setup for one of its jobs is open, the host deletes the account's
checkout disks, warm copies and retained replay output at once; nothing is kept
for a later fetch. When removal completes, the Linux host also clears the copy
of the job result kept for billing and any output the host generated. It removes
the workspace hash from the finished job. From the deleted disk’s record it
removes the repository key, workspace hash, mirror references and the identity
of the disk it copied. Usage records, pending reports and the records that
prevent another run or fetch remain.

A client that stays connected holds the deletion back for at most an hour
after its job ended. (For accounts that are not closed, finished job results
stay fetchable for 24 hours as before.) The host stops advertising deleted disks as
warm. Attached, queued, or recovering disks wait until idle. Quarantined disks
are also deleted. Deleted disks do not go into quarantine. Failed deletions use
exponential backoff from one minute to six hours. Ordinary low-disk
eviction runs independently.
