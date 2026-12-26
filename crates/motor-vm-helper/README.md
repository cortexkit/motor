# motor-vm-helper

`motor-vm-helper` is a Linux root service that owns Firecracker job VMs, their
disks and their network, and hands the unprivileged host agent relay descriptors.
Every job VM cold-boots with its own vCPUs and RAM. Each VM runs in a Firecracker
virtual machine monitor (VMM) process.

[docs/linux-microvm.md](../../docs/linux-microvm.md#motor-vm-helper) describes
its host prerequisites, installation, protocol, restart behavior and tests.
The helper's fixed storage root is `/var/lib/motor-vm`, the root-trusted bind
view of `/srv/build/vm`. Install and enable the versioned
`systemd/motor-vm-storage.mount` unit (installed as `var-lib-motor\x2dvm.mount`,
the name systemd requires for that path) and
`systemd/motor-vm-storage-private.service` companion before starting the helper.
The companion runs `mount --make-rprivate` after mounting, so mounts cannot
propagate back through the source alias; the helper requires it. The install
sequence is in the host prerequisites linked above. Root-owned data below an
unprivileged-owned parent is not sufficient: all VM reads use the protected
mounted path.

## Job VM cgroups and restarts

Job VMs follow these rules:

1. **Independent lifetime.** Job VMMs run under `/sys/fs/cgroup/motorvm.slice`,
   outside `motor-vm-helper.service`. The jailer enters its VM leaf before exec;
   each leaf is newly created, has `cpu.max` for the request, and sets neither
   `memory.max` nor `memory.high`. The slice has a checked aggregate MemoryMax
   protecting host services; a per-VM memory limit must not reclaim toolchain
   persistent-memory (pmem) pages another VM of the account uses. Host admission
   and balloons manage residency.
   Tests: `job_leaf_is_new_and_does_not_set_memory_limits`
   (`src/linux/cgroup.rs`) and `job_child_is_placed_before_exec`
   (`src/linux/job/tests.rs`).
2. **Prefer the VMM as host out-of-memory (OOM) victim.** The helper verifies the
   process is `firecracker`, writes `oom_score_adj=1000`, reads it back and requires it to
   exceed both the helper's score and every process of the authenticated host
   uid. Any failed check refuses the start. This is preference, not
   proof that the kernel cannot kill a control-plane process. Test:
   `job_vmm_oom_score_is_read_back_above_host_and_helper`
   (`src/linux/job/tests.rs`).
3. **Restart and exit evidence.** Host disconnect or helper restart leaves job
   VMMs running in the independent slice; adoption checks the recorded process
   and cgroup identity. On exit the helper captures the leaf's final
   `memory.events` `oom_kill`, persists the report before deleting cgroup
   evidence, and replays it until the host durably acknowledges it. Missing
   evidence is not a zero count: when the host's exit-evidence deadline expires
   without a report, it settles that job as `lost` with no invented OOM cause.
   Tests:
   `helper_restart_re_adopts_a_live_vmm_without_killing_it`,
   `adoption_refuses_a_cgroup_with_the_wrong_uid`, `final_oom_evidence_is_not_invented`,
   and root/systemd `isolated_job_vmm_survives_helper_service_restart`
   (`src/linux/job/tests.rs`). The service test uses a fixture VMM, not a real
   job guest.

## Credential store

1. **Root owns the set.** Root's `motor-vm-helper set-remote-cache --account
   ACCOUNT --config /absolute/config.json --read-key /absolute/read-key
   [--write-key /absolute/write-key]` validates and atomically replaces a complete
   account set under `/var/lib/motor-vm/remote-cache`. Directories are root-owned
   0700 and files 0600; unsafe source paths, symlinks and key modes are refused.
   `motor-host` cannot open the store or receive key bytes. Replacing a set needs
   no drain; the next VM start reads it. Tests:
   `validation_matches_operator_subject_prefix_schema_and_generation_checks`,
   `invalid_credential_errors_never_include_secret_input` and root-only
   `isolated_source_and_store_never_follow_links_or_accept_unsafe_keys`
   (`src/linux/cache/tests.rs`). Full command/source requirements are in
   [hosted-host.md](../../docs/hosted-host.md#root-remote-cache-credential-command).
2. **Deliver only what this boot needs.** Jobs get the config and read key.
   Only a job with a verified cache-write grant also gets the write key for its
   runner. Recovery VMs and unprovisioned accounts get no credential drive.
   Each read-only drive is nonce-bound to its boot, mode 0600, and owned by
   that VM's exclusive jail uid inside a root-only
   boundary. The guest validates it before installing config 0444 and keys 0400
   for the runner in tmpfs. Keys never reach host-agent memory, workspace disks,
   published images, stored job replay records or logs. The helper removes the temporary
   drive before releasing the jail/uid, including cleanup after restart. Tests:
   `credential_boot_is_read_only_nonce_bound_and_absent_for_unprovisioned_vms`,
   `isolated_credential_image_is_removed_on_restart_and_release_before_uid_reuse`
   (`src/linux/job/tests.rs`),
   `job_credential_staging_requires_matching_grant_and_keeps_read_key`,
   `isolated_account_drives_rotate_at_next_start_and_never_reuse_nonces` and
   `isolated_store_and_drive_refuse_host_and_other_jail_uids`
   (`src/linux/cache/tests.rs`).

## Image copies

Publishing an image and copying it for an account can take minutes. The helper
starts VMs and prepares disks meanwhile. A copy is written to a folder named
`.<name>.partial`, checked, synced to disk and only then renamed, so what a crash
leaves is never taken for an image; the next attempt deletes it. Each image has a
lock file that its copies hold, and a removal is refused while they do. Tests:
`an_image_copy_delays_no_reservation_and_no_request_for_an_unknown_job`
(`src/linux/job/tests/start_tests.rs`) and, root only,
`isolated_a_copy_cut_off_by_a_crash_is_no_image_and_the_next_attempt_replaces_it`
and `isolated_a_removal_leaves_an_image_that_is_being_copied`
(`src/linux/images/tests.rs`).

A removed image can be published again under its name from the same staged
files. The helper deletes staged files only for an image that is published, or
that it removed after a complete publication; `pins/<generation>.removed` records
the latter. Test:
`isolated_a_removed_image_comes_back_only_from_its_own_staged_files`.

## Stopping the service

The unit uses `KillMode=mixed`, so SIGTERM reaches only the helper. It takes
SIGTERM and SIGINT on one thread, refuses new requests, waits for the ones that
change a disk or a VM, and exits. A publication or an account's image copy is cut
off; the next request deletes the partial copy and starts again. Job VMs live in a
separate slice and survive. Tests:
`shutdown_waits_for_paused_start_and_refuses_previously_authorized_lifecycle` and
`shutdown_does_not_wait_for_a_paused_exit_collector` (`src/linux/server/tests.rs`).

## Network policy

The host's `motor_tenant` nftables table holds one set of rules per job VM. On a
shared build server it also cooperates with the host's `motor_net`: only an exact helper-maintained `tenant_taps` set escapes that
table's unrelated-forwarding drop. The versioned set is persisted empty; the
helper and installed loader serialize runtime delegation with a private network
lock. No wildcard TAP allowance bypasses the build-server job rules.

The policy explicitly accepts validated public IPv4 egress and established
return traffic, then drops unmatched TAP traffic. Host, private, other-VM,
IPv6, spoofed-source and unsolicited inbound traffic are denied. Unknown TAPs
and a `closed_taps` gate fail closed. The helper maintains only comment-owned,
exact-TAP/source IPv4 UFW route grants to the existing uplink; it adds no reverse
inbound grant and does not change foreign UFW rules. Restrictive nft policy is
installed before those grants, and an error keeps the affected registered TAPs
closed and unready. Install the updated host network tooling and run its
`--check` as root; a legacy or incomplete policy is not silently delegated.
During install-order upgrades, `--apply` can leave VMs explicitly `FENCED`
while installing the base policy. Only a successful `--check` after helper
reconciliation confirms the complete forwarding path.

Each VM has a named `tenant_mtap<N>_egress` counter, referenced only by its
public forward rule. Rule chains may be rebuilt atomically for policy upgrades,
but live named counters are never recreated. The helper reads the counter when
the VM has exited, then deletes that VM's rules, counter, route grant and TAP.

An invalid or missing uplink closes every gate without disabling the helper
socket: status, stop and cleanup keep working, and a job start is refused.

Trust refusals name the exact offending input or ancestor, numeric uid/gid,
permission mode and symlink status. Root ownership alone does not exempt a
symlink: provision regular files in protected directories rather than relaxing
the no-symlink policy.

## What older versions left

Older versions ran one long-lived VM per account. The helper still honours three
things such a version can leave on a server:

- A registration in `/etc/motor-vm-helper/tenants/<name>.json` keeps its
  `tap_index` out of the range that job VMs use, because the interface and its
  firewall rules may still exist.
- Data of a removed account in `/var/lib/motor-vm/removed/<name>-<unix seconds>`
  is deleted once it is seven days old (`src/removal.rs`).
- Settings in `/etc/motor-vm-helper.json` that only those versions used
  (`slots`, `uid_base`, `job_account_range` and the snapshot, loader and proxy
  settings) are accepted, ignored and named once in the journal.
