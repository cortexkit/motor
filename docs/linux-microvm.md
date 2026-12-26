# Linux microVM components

Linux hosted VMs use the root helper and an unprivileged guest runner.

| Binary | Role |
| --- | --- |
| `motor-vm-helper` | Starts job and recovery VMs with the Firecracker jailer; owns disks, cgroups, TAPs and cache credentials. |
| `motor-runner` | Prepares the checkout and runs one systemd-sandboxed job in the guest. |

`motor-host` uses `mode: "per_job"`. Each VM boots from the published job
`rootfs.ext4` and `toolchain.ext4`. Runner arguments are passed on the kernel
boot line. The standalone loader is not used by a runner backend.

A job VM returns unused memory to the host through the virtio balloon's
free-page reporting, in 128 KiB blocks so that scattered free pages can be
reported. In per-job mode the guest also keeps its file cache at or below 1 GiB:
every two seconds the runner asks the kernel to reclaim file cache above that
bound from the guest's root cgroup, which covers both preparation and the job.
This reclaim never moves anonymous memory to swap, and it is best-effort: a
failed request is logged once and the job continues. Boat sandboxes do not
trim their cache this way.

## motor-vm-helper

The helper is a Linux-only root service. `motor-host` stays unprivileged and
sends bounded identities and operations, not arbitrary paths, executables,
environment or argv.

### Host prerequisites

The paths below are fixed by this build. `/var/lib/motor-vm` is the helper's
storage root and has no override. It is a bind mount of the root-owned `/srv/build/vm`
directory on a reflink-capable XFS filesystem. All ancestors of the mounted
view are root-owned;
`/srv/build` itself may remain owned by the unprivileged build account. Root VM
services must use the mounted view, not the source spelling. Renaming the source
from its writable parent does not move an already established bind mount. The
`motor-vm-storage-private.service` companion makes the protected view recursively
private after the bind is mounted; a shared bind would otherwise propagate
chroot mounts back into the source alias. The helper requires that companion.

- Linux with cgroup v2, `openat2`, pidfds and `cgroup.kill`,
  and XFS with reflink support backing `/srv/build/vm`.
- systemd 254 or newer. The helper is a root system service. It puts job VMs in
  `motorvm.slice`, which needs the cpu, cpuset, memory and io controllers.
- The official Firecracker 1.17.0 `jailer` and `firecracker` executables in
  `/usr/local/lib/firecracker/1.17.0/`. The `jailer` and `firecracker` fields of
  the helper's config must name exactly these two files; `check-config` and the
  service start refuse any other path. The helper checks both versions before
  the first VM start and again whenever one of the files has changed.
- All binaries, config and image files and their ancestors root-owned, not
  group- or other-writable, and not symlinks.
- An unused `job_vms.uid_base` / `job_vms.uid_count` range with no passwd or
  Name Service Switch (NSS) entries.

### Install

```sh
cargo build -p motor-vm-helper --release --locked
sudo install -m 0755 target/release/motor-vm-helper /usr/local/libexec/motor-vm-helper
sudo install -m 0644 crates/motor-vm-helper/systemd/motor-vm-helper.service /etc/systemd/system/
sudo install -d -o root -g root -m 0755 /srv/build/vm /var/lib/motor-vm
# The unit's name must be the systemd escape of /var/lib/motor-vm; the checkout
# keeps it as motor-vm-storage.mount because Windows file names can't hold \.
sudo install -m 0644 crates/motor-vm-helper/systemd/motor-vm-storage.mount '/etc/systemd/system/var-lib-motor\x2dvm.mount'
sudo install -m 0644 crates/motor-vm-helper/systemd/motor-vm-storage-private.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now 'var-lib-motor\x2dvm.mount'
sudo systemctl start motor-vm-storage-private.service
systemctl is-active motor-vm-storage-private.service
findmnt --noheadings --output PROPAGATION /var/lib/motor-vm
mountpoint /var/lib/motor-vm
```

The propagation query must report `private`, not `shared`. Install the companion
before activation; the mount wants it, and `BindsTo=` stops it if the bind goes
away so a later activation reapplies privacy. Apply storage-unit changes only
after stopping/draining VMs, not during a qualification run.

The helper unit requires the mounted view through `RequiresMountsFor=`. Install
and activate the mount before building images. Use the [host installer](hosted-host.md)
for helper configuration, the outbound policy, jobs slice and startup. Do not
change ownership of `/srv/build` to work around the helper trust checks.

The socket is `/run/motor-vm-helper.sock`, `root:<socket_gid>`, mode `0660`.
Only uids listed in the config are admitted, checked with `SO_PEERCRED`.

Verify with `systemctl status motor-vm-helper`. To remove it, drain and stop
every client instance, then `systemctl disable --now motor-vm-helper`.
Persistent images may stay. Never remove a live
VM jail or cgroup by hand. Keep the job UID range unchanged while the service
is stopped so that it can identify processes left by that range.

### Job VM interface and lifecycle

The helper accepts bounded, newline-delimited JSON operations from authorized
peers. A job start names `job_id`, `account`, `workspace_disk_id` and
`image_generation_id`, with `vcpus`, `memory_mib`, optional `burst_mib` and a
`kind` of `job` (default) or `recovery`. It accepts neither
caller paths nor key material. Relays return descriptors; the host never gets
the Firecracker API socket.

Job VMs have the following contracts. The named portable tests exercise the
implementation with fixtures; root-only tests need a dedicated operator host.

1. **Cold boot, not snapshot restore.** Each job VM gets its requested vCPUs and
   sized RAM, a read-only root, a read-only account toolchain on virtio-pmem,
   and one writable workspace on virtio-blk. Virtio-pmem presents a file-backed
   persistent-memory device; direct access (DAX) maps those toolchain pages
   without a second guest page-cache copy. There is no bundle drive: bundles
   use the host-to-runner channel. Image generations are immutable and pinned
   at admission; later publication does not replace files in use. Toolchain
   copies use full physical blocks, not reflinks shared across accounts. Tests:
   `cold_boot_uses_request_size_and_exactly_the_three_job_images`
   (`crates/motor-vm-helper/src/linux/job/tests.rs`),
   root-only `isolated_publication_verifies_pins_and_seals_acl_ready_physical_account_images`
   (`crates/motor-vm-helper/src/linux/images/tests.rs`),
   `generations_pin_at_claim_across_publication_gc_attachment_and_restart`
   (`crates/motor-host/tests/it/job_admission/storage/images.rs`).
2. **One disk attachment.** Workspace identity is `(account, workspace hash)`.
   Same-workspace jobs may be admitted and queued, but no disk is attached to
   two VMs. The host never mounts, parses or runs Git on guest-written disks.
   Tests: `disk_identity_uses_account_and_hash_ignoring_cold_and_foreign_hints`
   (`crates/motor-host/tests/it/job_admission.rs`) and
   `attached_disk_is_refused_by_identity_and_inode_until_released`
   (`crates/motor-vm-helper/src/linux/job/tests.rs`).
3. **Same job sandbox.** The guest runner in a job VM performs checkout,
   sibling/dependency preparation, read-only source sealing and returned files.
   Before runner start, per-execution records, events, output and returned-file
   history are cleared; mirrors, workspace catalog, snapshot pins and retirement
   metadata remain warm. The toolchain must mount with DAX before the workspace
   is mounted. Root and containers inside commands are not provided. Sandbox
   test: `isolated_job_vm_preserves_full_sandbox_contract`
   (`crates/motor-host/tests/it/job_contract.rs`), which checks all of
   [job-isolation.md 4.4.2](job-isolation.md#4-processes) in a real job VM. Naming
   this operator test does not establish that it has passed. Cleanup tests:
   `job_vm_cleanup_pins_only_execution_history_and_preserves_warm_state` and
   `job_vm_cleanup_never_follows_history_symlinks`
   (`crates/motor-runner/src/tenant_agent/paths.rs`); DAX test:
   `daxless_boot_refuses_before_workspace_mount_or_account_input`
   (`crates/motor-runner/src/tenant_agent/per_job.rs`).
4. **Memory and accounting.** Guest RAM is
   `ceil((mem_mib + burst) / 0.75)` MiB; stated memory stays `mem_mib`, while the
   job's MemoryMax includes burst. Admission debits stated memory plus boot
   reserve until runner hello, never burst. Pressure control uses host-measured
   guest-RAM residency excluding pmem; guest samples are audit-only. Tests:
   `guest_ram_rounds_limit_up_after_contract_burst_not_admission_debit` and
   `queued_and_booting_debits_end_once_on_hello_not_on_boot`
   (`crates/motor-host/tests/it/job_admission.rs`). Host virtual machine monitor
   (VMM) cgroups and out-of-memory (OOM) evidence are specified in the
   [helper README](../crates/motor-vm-helper/README.md#job-vm-cgroups-and-restarts).
5. **Durable replay before power-off.** The host persists runner frames and
   serves callers from its replay store even when detached. The guest can power
   off only after the terminal is acknowledged as stored. Host restart adopts
   the VM and resumes from the stored sequence, dropping duplicates. Tests:
   `detached_caller_retains_raw_output_returns_terminal_and_one_usage_across_poweroff_and_restart`
   and `host_down_while_command_finishes_resumes_last_sequence_and_drops_duplicate_output`
   (`crates/motor-host/src/server/job/tests/replay_tests.rs`). Bounds and retention
   are in the [host README](../crates/motor-host/README.md#per-job-replay-store).

### Job VM settings

The root-owned helper configuration accepts an optional
`job_vms.fixed_path_repositories` map, for example:

```json
{"acct:01ARZ3NDEKTSV4RRFFQ69G5FAV": ["/home/project"]}
```

Keys must be `acct:` or `org:` account subjects. Values are lists of distinct
absolute repository roots without whitespace, or `["*"]` alone. A missing map,
missing account or empty list leaves fixed paths off. Helper startup and the
read-only `check-config` command refuse malformed maps. The helper uses the
account in its root-owned workspace registry to supply the fixed-path policy
to Job VMs, never Recovery VMs. Neither the start request nor guest input can
add roots. For a new worktree with `fork_checkouts: true`, the helper copies
an eligible warm checkout disk from the same account and repository. The host asks
for the copy before it answers the caller's first `have`, and again at boot only if
no copy was recorded ([details](hosted-host.md#new-per-job-worktrees)). If no donor
can be copied, or forking is disabled, the new disk starts empty. An existing
disk is never replaced.
The list travels on a job VM's boot command line, so settings validation refuses
lists too long to fit. Use `"*"` to enable every repository of the account, or list
fewer roots.

The host JSON's required `per_job` settings have no compiled-in defaults:

| Setting | Purpose |
| --- | --- |
| `fork_checkouts` | Copy a new worktree's checkout disk from the repository's chosen warm disk. When false, new worktrees start empty. |
| `vcpu_ceiling` | Maximum job vCPUs, bounded by online CPUs. |
| `permit_budget` | Overcommitted host vCPU permits, from the ceiling through four times online CPUs. |
| `host_reserve_mib` | Available-memory reserve in MiB. |
| `boot_reserve_mib` | MiB added to each pre-hello admission debit. |
| `per_vm_overhead_mib` | MiB above the [memory share](hosted-host.md#the-memory-share-of-a-build) before resident RAM counts as overage. |
| `reclaim_timeout_ms` | Balloon-reclaim wait before rechecking pressure. |
| `hysteresis_mib` | MiB above the reserve required before balloon deflation. |
| `workspace_disk_cap_bytes` | Sparse disk cap and growth reservation bound; a raised cap grows existing disks at their next claim, a lowered one never shrinks them ([hosted-host.md](hosted-host.md#per-job-mode-settings)). |
| `boot_deadline_ms` | Boot-to-runner-hello deadline. |
| `recovery_timeout_ms` | Recovery-start deadline. After it expires the disk is checked once more with twice the time, then deleted ([hosted-host.md](hosted-host.md#per-job-exit-evidence-and-workspace-recovery)). |
| `exit_evidence_bound_ms` | Bound from observing a gone VMM to missing-evidence settlement. |
| `teardown_timeout_ms` | Failed guest-channel teardown bound. |

Time settings are milliseconds. Parsing and runtime selection are covered by
`per_job_mode_refuses_each_unset_setting_without_defaults` and
`complete_per_job_config_selects_image_managed_runtime`
(`crates/motor-host/src/main.rs`). Per-job startup requires helper readiness and
an active published, verified image generation before ingress opens.

The helper owns the account credential store. Root's `motor-vm-helper
set-remote-cache` installs a complete set atomically; only future starts see a
replacement. Jobs get read credentials, and only jobs with a verified cache-write
grant get the write key. Recovery gets neither. See the
[root command and source-file requirements](hosted-host.md#root-remote-cache-credential-command).

## Tests

The portable suites run on macOS or Linux without KVM:

```sh
cargo nextest run -p motor-vm-helper --lib --bins --locked
cargo nextest run -p motor-host --lib --bins --locked
```

The feature-gated lanes fail, rather than skip, when a prerequisite is missing.
They run as root, create mounts, cgroups and systemd units, and use fixed uids,
so run them only on a disposable trusted Linux host, never in hosted CI or a
build job. Prefix each with the Git-config clearing from
[CONTRIBUTING.md](../CONTRIBUTING.md#prerequisites).
The service lane also requires `/etc/motor-network.json` from the explicit-uplink
network installer and that interface UP with its configured public IPv4 address;
it reconciles real host policy rather than using the portable fixture's example.

| Command | Needs | Covers |
| --- | --- | --- |
| `sudo ... cargo test -p motor-vm-helper --features linux-root-tests --lib` | Root and `CAP_SYS_ADMIN`, scratch on a native Linux filesystem | Filesystem, credential, mount-resolution and descriptor handling |
| `sudo ... cargo nextest run -p motor-vm-helper --features linux-service-tests --lib` with `MOTOR_VM_TEST_JAILER` and `MOTOR_VM_TEST_FIRECRACKER` | Root, systemd 254+ as PID 1, cgroup v2, unused uid/gid 200000, the official jailer, and the static fixture built from `fixtures/firecracker.c` | Job VMs across helper restarts, their cleanup, and the real jailer layout |
| `cargo nextest run -p motor-vm-helper --features linux-service-tests --lib -E 'test(=linux::job::tests::isolated_job_vmm_survives_helper_service_restart)'` | Root, systemd, cgroup v2, pinned jailer and static fixture, exclusive fixture uid | Job VMM slice, OOM score, restart adoption and exit evidence; not a real guest boot |
| `cargo nextest run -p motor-host --lib -E 'test(=tests::job_contract::isolated_job_vm_preserves_full_sandbox_contract)' --run-ignored only --no-tests fail` | Dedicated root/KVM host and the test's explicit real-job-VM fixture | Full in-job sandbox contract in 4.4.2 |

Build the jailer-layout fixture with
`cc -static -O2 -o target/helper-fixture/firecracker crates/motor-vm-helper/fixtures/firecracker.c`.
It is a stand-in that records its uid and root, not a VMM. Do not run two copies
of the service lane at once: both use the same transient unit name and fixture
uid.

`cargo nextest list -p <crate> --features linux-root-tests --locked` compiles
those tests without privileges.

Portable fixtures do not prove real guest boot, DAX, virtual-socket (vsock)
transport, network isolation or in-VM systemd behavior. Those require the root/KVM operator lanes
with prepared images; no skip counts as a pass.
