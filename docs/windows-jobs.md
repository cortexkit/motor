# Contract: Windows jobs

A caller can ask for a job to run on Windows. A runner instance started with
`--backend windows-vm` runs each such job in a fresh, disposable Windows virtual
machine on the Linux build server. This contract states how a Windows job is
requested, what it sees, how its paths and exit status differ from a Linux job,
and what is refused. [windows-image.md](windows-image.md) covers building and
qualifying the VM image; [wire-protocol.md](wire-protocol.md) defines the
records named here.

Tests in `crates/motor-runner/src/tests/windows_backend.rs` and
`windows_instance.rs` drive the production host code against a fake systemd
and a fake guest agent; they run in the portable suite on Linux. Tests named
`windows_qualification_*` (`crates/motor-runner/src/tests/windows_operator.rs`)
boot the real image and are operator-only.

## 1. Requesting Windows

1.1. A request selects Windows with `platform: "windows"`. An absent platform
means Linux. Test: `run_platform_uses_shared_tags_and_preserves_unknown_values`
(`crates/motor-protocol/tests/it/platform_contract.rs`).

1.2. `ck-motor` tries `windows_runners` in order. An empty list uses the legacy
`windows_runner_instance` and `windows_runner_state_root` pair as a single
build-server target. Without either configuration, or for an unknown platform,
it refuses with `platform_unsupported` before
opening any connection. Tests: `unconfigured_windows_and_unknown_platforms_refuse_before_any_channel`,
`windows_config_load_requires_safe_distinct_paired_keys`
(`crates/motor-module/tests/it/routing.rs`).

Each list entry has `name`, `host`, `port` (default 22), `user`, `host_key`
(an OpenSSH public-key line), `instance`, `state_root` and `max_concurrent`
(default 1). Names must be unique; instances may repeat on different machines.
The list takes precedence over the legacy pair. Example (documentation-only
addresses; supply verified host keys):

```jsonc
"windows_runners": [
  { "name": "portable", "host": "192.0.2.41", "user": "runner",
    "host_key": "ssh-ed25519 <verified-base64-key>",
    "instance": "windows", "state_root": "/srv/motor/windows" },
  { "name": "build-server", "host": "192.0.2.42", "user": "runner",
    "host_key": "ssh-ed25519 <verified-base64-key>",
    "instance": "windows", "state_root": "/srv/motor/windows" }
]
```

An entry's `state_root` must be an absolute POSIX path (for example,
`/srv/motor/windows`) or an ASCII drive-letter path with forward slashes (for
example, `C:/ProgramData/MotorRunner/state`). After the root, only ASCII letters,
digits, `/`, `.`, `_` and `-` are accepted. Exact `..` segments, backslashes,
whitespace and shell metacharacters are refused: the path is passed unquoted as
the remote command's `--state-root` argument. Validation errors identify the
entry and field as `windows_runners[INDEX] (NAME): FIELD ...`, including duplicate
names. Tests: `ordered_windows_config_accepts_ally_drive_root_and_mixed_posix_entries`,
`ordered_windows_config_refuses_unsafe_state_roots_with_entry_and_field`,
`ordered_windows_config_names_every_invalid_entry_field`.

An explicit endpoint uses only the existing vault-signed runner identity: no
ambient SSH configuration, identities or agents, no forwarded agent, and no
shared build-server SSH master. A private temporary `known_hosts` file pins
`host_key` with strict checking. The endpoint's dedicated non-admin account must
authorize the vault public key and serve the runner protocol through
`~/.cargo/bin/motor-runner connect --instance … --state-root … --job …`.
Account provisioning and runner installation happen on the runner, not through
ck-motor. The legacy build-server SSH path is unchanged. Tests:
`explicit_windows_endpoint_offers_only_vault_identity_and_never_legacy_host`,
`two_ssh_runs_share_one_master_and_one_vault_sign` (the latter needs local sshd
and checks explicit-endpoint authentication and a wrong host-key refusal too).

The explicit endpoint's handshake, status probe and job-channel handshake share
a three-second bound. Earlier entries that are unreachable, busy, or locally
reserved fall through to the next entry. The last entry is the queueing target:
`ck-motor` skips its busy probe and takes no local slot permit, so a queued job
holds no module-side capacity reservation. The runner owns admission and queueing
within the job's non-spill queue budget (30 minutes by default, capped by the
job timeout, unless explicitly overridden); Windows jobs cannot spill.
A received `runner_full` admission refusal may fall through from an earlier
entry; on the last entry, it can start another pass within the same queue
budget. A lost Run acknowledgement never causes a retry on another runner. A
queued job on the last runner can move to an earlier runner with a free slot
when it is next in dispatch order and the last runner confirms the job was
withdrawn before it started. If the last runner supports queue moves but does
not report queue position, `ck-motor` only asks to move when that runner reports
exactly one pending job. The caller keeps the same job ID and remaining queue
budget. The job's snapshot is captured once; a moved job sends its bundles
again to the new runner. Tests:
`ordered_windows_last_runner_admission_full_spends_shared_budget`,
`ordered_windows_all_busy_recover_on_whichever_runner_frees`,
`sole_queued_windows_job_moves_and_keeps_its_caller_id`,
`windows_queue_moves_jobs_in_reported_order_without_status_probes`,
`windows_move_racing_start_leaves_job_in_place_and_releases_permit`,
`neither_windows_job_moves_until_only_one_is_pending`,
`restart_without_move_reply_reattaches_to_withdrawn_job`,
`windows_queue_deadline_withdrawal_remains_queue_wait_exceeded`, and
`legacy_windows_queue_owner_never_receives_a_move_request`.
`ck health motor` includes each runner's sampled reachability and busy state;
a busy runner is not itself a module failure. Tests:
`ordered_windows_unreachable_handshake_falls_through_within_three_seconds`,
`ordered_windows_busy_refusal_resubmits_but_lost_ack_and_started_never_move`,
`ordered_windows_local_slot_reservation_falls_through_and_last_runner_queues`,
`ordered_windows_both_busy_queue_on_last_runner_with_non_spill_budget`,
`ordered_windows_health_reports_each_runner_reachability_and_busy_state`.

1.3. A runner lists the platforms it serves in its `hello` (`platforms:
["windows"]` for a Windows instance; empty for Linux). `ck-motor` sends a Windows
run only to a runner that lists `windows`; otherwise it refuses with
`platform_unsupported` and sends no `run`. Tests:
`windows_hello_gate_refuses_old_peer_without_sending_run`,
`windows_hello_advertises_explicit_platforms`.

1.4. Each instance serves exactly one platform. A runner refuses a request for
any other platform, including an unknown one, with `platform_unsupported` and
`ran: none`, before every other admission check, and records the refusal
durably. The refusal detail names the requested and the served platform. Tests:
`platform_refusal_precedes_ordinary_admission_checks`,
`platform_refusals_are_durable_no_start_terminals`,
`platform_wire_refusal_names_requested_and_served_platforms`
(`crates/motor-runner/src/tests/platform.rs`).

1.5. With `memory_sizes` enabled, a Windows `memory_mib` request (CLI: `--memory`
in GiB) sets the minimum job VM size. Hyper-V and QEMU report their configured VM
size in `hello.job_vm_memory_mib`. The job gets the whole VM, with no additional
memory limit. `ck-motor` keeps the configured order among fitting runners, queues
on the last reachable fitting runner, and only moves a queued job to another
fitting runner. A runner that omits the field does not fit a stated request. If all
configured runners answer and none fits, `ck-motor` refuses with
`request_rejected` and `ran: none` before uploading anything, naming the requested
size and what each runner reported (`unknown` when omitted). If a runner does not
answer and no reachable runner fits, ck-motor waits or reports the runner
unreachable, as for a job without a size. Requests without a memory size use the
existing route. Tests: `ordered_windows_memory_skips_small_and_unreported_runners`,
`ordered_windows_memory_queues_on_last_fitting_runner`,
`queued_windows_memory_job_never_moves_to_a_small_runner`,
`ordered_windows_memory_no_fit_refuses_without_upload`,
`ordered_windows_memory_unanswered_hello_keeps_placement_wait`, and
`hello_reports_fixed_windows_job_vm_memory_only`.

## Exclusive holds

Set the optional `hold_window` in the Hyper-V runner TOML to `always` or a UTC
`HH:MM-HH:MM` window. A timed window may cross midnight, but its endpoints must
differ. The Windows installer accepts `-HoldWindow` and requires
`-HoldWriter <account>` when setting it. The writer must be a dedicated local
Windows user, not a group, domain account, built-in identity, or Motor runner
account. A full reinstall must pass `-HoldWindow` and `-HoldWriter` again; a
binary update keeps the setting. If `hold_window` is unset, the runner ignores
holds.

Write `C:\ProgramData\MotorHold\hold\hold.json` with exactly two fields:
`{"owner":"nightly-check","expires_at":"2026-01-01T04:00:00Z"}`. The owner must
contain 1–64 lowercase ASCII letters, digits, or hyphens. The expiry must be RFC
3339 UTC (`Z` or `+00:00`) and in the future. With `always`, it must be no more
than three hours ahead. With a timed window, the hold is honoured only during the
window and must expire by the end of that occurrence. The runner ignores reparse
points, non-regular files, files larger than 4 KiB, and malformed holds. It logs
each distinct invalid input once.

While a hold is pending, a new fleet job may use a free VM slot only if every
running job and the new job have explicit time limits and the new job's time
limit, including a setup allowance, does not extend past the latest deadline of
the running jobs. Otherwise, the runner refuses the job before it starts with
`runner_draining`, and ck-motor tries the next configured Windows runner, so the
job runs on the other machine when it has room. Accepted work finishes normally.
A granted hold refuses all new runs.

Once no job is running or queued and VM cleanup has finished, the runner
atomically publishes the same two fields to
`C:\ProgramData\MotorHold\grant\granted.json`. It removes the grant when the hold
disappears, expires, or ceases to be honoured. The hold folder is writable by
`-HoldWriter` (for example, the self-hosted GitHub Actions runner account) and
readable by LocalSystem. The grant folder is writable by LocalSystem, which runs
the Motor service, and readable by Users. Neither folder inherits permissions
from `C:\ProgramData`. A hold does not change operator drain or resume. Health
reports `held for <owner> until <time> (granted: true/false)` in
`admission_blocked` unless a qualification requirement or operator drain takes
precedence.

If a fleet job was refused, the runner ignores holds for 60 seconds when that
hold ends or its owner changes, so retrying jobs can start. Refreshing a hold's
expiry without changing its owner does not start this turn. If no job was
refused, there is no turn.

The shared `hold::tests` cover the window boundaries, 3-hour cap, and fleet turn.
The portable tests `honoured_hold_refuses_hyperv_run`,
`hyperv_cleanup_must_finish_before_hold_is_granted`, and
`unset_hyperv_window_ignores_hold` cover refusal, health, grant publication and
opt-in. The Windows-only tests are
`hold_refuses_file_reparse_point_instead_of_reading_its_target` and
`hold_refuses_an_open_directory_as_nonregular`. Installer coverage includes
`test_hold_window_is_opt_in_and_requires_a_writer`,
`test_hold_writer_identity_checks_are_wired`, and the checks in `test_hold.ps1`:
`hold-window-validation`, `hold-writer-rejects-group`,
`hold-writer-rejects-built-in-identity`,
`hold-directories-separate-writers-and-readers`, and
`hold-directories-refuse-reparse-points`. The ck-motor routing test is
`ordered_windows_last_stopped_or_draining_revisits_first_when_free`.

## 2. Platform echo

2.1. A Windows instance echoes `platform: "windows"` in `accepted`. A Linux
instance's `accepted` omits the field, so older callers see unchanged bytes.
Tests: `platform_wire_echo_and_linux_hello_preserve_the_served_platform`,
`accepted_platform_echo_is_optional_and_round_trips`,
`linux_run_omits_platform_and_forwards_linux_echo`.

2.2. If a Windows request is accepted without the Windows echo, `ck-motor`
forwards the acceptance, cancels the job, and follows it to its terminal
record; it never lets the job run as if it were on Windows. Test:
`windows_wrong_or_absent_accepted_echo_is_forwarded_and_cancelled`.

2.3. The instance a job ran on is stored with the job, so attach, cancel and
status after a `ck-motor` restart reach the same instance. Tests:
`windows_run_binding_echo_and_reconnect_survive_module_restart`,
`detached_windows_cancel_retry_keeps_the_persisted_instance`.
For explicit endpoints the entire endpoint and host-key pin are stored before
Run, so configuration reordering or editing cannot redirect an admitted job.
Test: `ordered_windows_runners_prefer_first_and_persist_full_binding_across_restart`.

## 3. What a Windows job sees

3.1. Every job boots its own VM from a copy-on-write overlay of the sealed
baseline image. The Windows service hashes the baseline once at each startup,
compares the configured SHA-256, and stores its file identity in a protected
`state\parent-verified.json` record. A read-only service handle stays open for
the service lifetime; Prepare and Run compare the recorded identity before any VM
boot, and refuse if the record is missing or the parent changed. Restarting the
service rehashes the parent before another job can start. ChangeTime is recorded
for diagnosis but is not an identity gate because Hyper-V may update it while
reapplying an identical ACL. The operator-only `qualify-disconnect` path runs with
the service stopped and reuses this protected record using the same identity
fields while holding its own no-write/delete handle; a privileged writer during
that stop gap is trusted, and a later service start performs a fresh full hash.
The overlay is deleted after the job; nothing a job writes to the system disk
reaches a later job. Tests: the native fixture in
`script/windows-runner/test_scripts.ps1` covers service-start hashing, the
lifetime write/delete guard, a same-size rewrite with restored LastWriteTime,
ChangeTime-only qualification reuse, and identity/record changes; the full
Hyper-V qualification is operator-only.

Windows Error Reporting writes minidumps for crashing job processes to
`C:\CrashDumps`. The job account can read the dumps; the VM keeps at most 10,
and they are deleted with the job VM. To retrieve a dump, copy it into the job's
checkout and name that path in `return_paths`. Files under `target/` can be
returned through the agent's own junction to the build cache. Other links or
junctions on the requested path are refused.

The checkout is a plain copy of the snapshot's files, exported from the commit
with `git archive`: it has no `.git` folder, so a `git` command run in it fails
with `not a git repository`. The job's `CK_REMOTE_SOURCE_COMMIT` environment
variable (see 3.4) names the commit.
Before starting the command, the host writes one line to the job's stderr:
`motor: this Windows checkout has no .git folder (a plain copy of commit <CK_REMOTE_SOURCE_COMMIT>); run git commands on Linux or locally.`
The placeholder is replaced by the same commit used for the job's environment;
the notice precedes all command output and is not emitted for Linux jobs. Tests:
`windows_backend_checkout_notice_precedes_all_command_output`,
`linux_command_has_no_windows_checkout_notice`.
Run steps that need Git metadata, such as listing tracked files or reading
history, on Linux, where the checkout keeps a read-only `.git`, or on the
caller's machine. Source: `crates/motor-runner/src/windows/prep.rs`.

3.2. The VM has no network device. The command can use loopback inside the
guest and nothing else. A request for outbound network is refused with
`network_unsupported`. Tests: `windows_qualification_no_network_but_loopback_works`
(operator-only); source `crates/motor-runner/src/network.rs` (`unsupported`).

3.3. The command runs as the guest's standard, non-administrator `motor-job`
user, through Git Bash (`bash -c <command>`), inside a Windows Job Object that
is killed as a whole on cancel. The guest agent refuses an elevated token. Test:
`windows_qualification_cancel_kills_detached_grandchild` (operator-only).

3.4. The environment starts with Windows' `CreateEnvironmentBlock` for the job
user, after loading that user's profile, without inheriting the agent service's
environment. Failure to obtain the block refuses the job before launch. The
request's filtered variables are applied over this base (the same predicate as
Linux; see [job-isolation.md](job-isolation.md#5-environment-from-the-caller)),
with the agent's values forced, case-insensitively, for `PATH`, `RUSTUP_HOME`,
`HOME`, `USERPROFILE`, `CARGO_HOME`, `TMP`, `TEMP`, `SystemRoot`, `SystemDrive`,
`CK_REMOTE_SOURCE_COMMIT`, `CARGO_NET_OFFLINE=true`, and
`CARGO_NET_GIT_FETCH_WITH_CLI=true`. The agent sets `GIT_CONFIG_GLOBAL` to the
job Cargo home's runner-owned config, disables system Git config and interactive
prompts, permits only the `file` protocol, and supplies Git URL rewrites from the
job's bundled mirrors. Request Git-config overrides are ignored. Standard Windows
values such as `PATHEXT`, `APPDATA` and `LOCALAPPDATA` survive. The agent does not
synthesize `HOMEDRIVE` or `HOMEPATH` if Windows omits them. Tests:
`standard_user_environment_survives_job_overrides`,
`request_overrides_base_but_not_agent_owned_values`,
`environment_source_failure_propagates_and_owned_blocks_are_always_released`,
`forced_environment_wins_case_insensitively_and_thread_counts_survive`
(`crates/motor-winagent`), plus the Git bundle rewrite fixture in the same crate,
and `windows_qualification_standard_user_environment` (operator-only).

The runner also supplies `CK_REMOTE_SOURCE_CLEAN` when it can compare the
snapshot to the sender's `HEAD`. The agent passes that value through without
changing it; the runner drops caller overrides case-insensitively. See
[snapshot contents §6.3.1](snapshot-contents.md#6-where-it-lands) for when to
use `CK_REMOTE_SOURCE_COMMIT` in a build stamp.

The initial native `PATH` puts Rust's `cargo\bin`, Git's `cmd`, the installed
Git `ucrt64\bin` (or `mingw64\bin`), Git's `usr\bin`, and PowerShell 7 before
Windows' machine-then-user `PATH`. Equivalent case-insensitive path entries are
deduplicated, keeping the first; managed tools win executable-name conflicts.
So a bare name that both Git and Windows provide resolves to Git's GNU tool,
even from `cmd /c`: `timeout`, `find`, `sort` and similar take GNU arguments.
Call the Windows tool by its full path when that is what you need, for example
`%SystemRoot%\System32\timeout.exe`.
Git Bash may prepend its own normal shell directories. A caller cannot replace
`PATH` through the request allowlist. Test:
`managed_paths_win_and_windows_machine_then_user_paths_survive`.

3.5. The toolchains are the baseline's machine-wide Rust 1.99.0 and 1.100.0 for
`x86_64-pc-windows-msvc`, each with clippy, rustfmt and the
`aarch64-pc-windows-msvc` target. The default and `stable` remain 1.99.0;
repositories can select the preinstalled 1.100.0 offline with `rust-toolchain.toml`
or `+1.100.0`. Jobs can't add toolchains or targets: `rustup target add` and
`rustup toolchain install` fail inside a job, so a check needing another target,
such as `x86_64-pc-windows-gnu`, runs on Linux instead. The baseline also includes cargo-nextest 0.9.152, MSVC Build
Tools, Git, Bun and PowerShell 7.6.7 at `C:\Program Files\PowerShell\7`.
`cargo-nextest.exe` is installed beside Cargo at `C:\rust\cargo\bin` so
`cargo nextest` works offline. The job can read and execute the
PowerShell installation but cannot write files or create entries anywhere in it.
Its directory is provisioned on machine `PATH` and precedes Windows PowerShell
5.1 in the job `PATH`; 5.1 remains available. Native children receive Windows
`TEMP`/`TMP` paths even when Git Bash displays a POSIX form. Tests:
`job_path_has_powershell_7_before_windows_powershell`,
`windows_qualification_standard_user_environment`, and
`windows_qualification_baseline_machine_wide_toolchain_and_msvc_build`
(operator-only).

3.6. The VM process on the host runs as the `motor-qemu` account in a transient
systemd unit with a private network, strict system protection, access only to
`/dev/kvm`, the instance's fixed CPU set, a memory cap of the guest's memory
plus 2 GiB, 256 tasks, and a size cap on the overlay's growth (default 40 GiB).
Tests: `windows_backend_qemu_unit_has_confined_account_fixed_paths_limits_and_offline_devices`,
`windows_qualification_qemu_and_preparation_accounts_are_confined` (operator-only).

3.7. One VM runs at a time: the instance fixes every job's weight and its
`max_weight` at 4, and the VM takes a host-wide slot lock. If the slot is held
(for example by the standing build VM), the job is refused before start with reason `runner_full` and `windows_slot_busy` in `refusal_detail`. Tests: `windows_weights_are_fixed_and_warm_builds_and_caller_catalog_are_disabled`,
`windows_backend_slot_busy_comes_from_child_code_75_before_hello_deadline`,
`windows_qualification_one_vm_slot_lock_refuses_without_boot` (operator-only).

## 4. Paths

4.1. Windows has no caller path to reproduce, so the runner maps it. A caller
path `P` becomes `C:\m` followed by `P` with `/` turned into `\`: `/Users/me/project`
becomes `C:\m\Users\me\project`. The workspace, siblings and `cwd` are
mapped the same way. Test: `every_invalid_windows_path_rule_is_refused`
(`crates/motor-winagent/src/lib.rs`).

Windows does not advertise `hello.sibling_paths`: its staging-export backend
retains the rule that siblings share the repository root's parent directory.
Test: `in_place_and_windows_siblings_still_require_neighbours`.

4.2. The `started` record carries `path_mapping: {host_prefix: "/",
guest_prefix: "C:\\m"}` so the caller can translate paths in output back.
`ck-motor` forwards it unchanged. Linux jobs omit the field. Tests:
`windows_backend_streams_collects_and_preserves_full_width_status_at_wire_seam`,
`started_path_mapping_round_trips_native_windows_prefixes`,
`started_mapping_is_optional_and_absence_keeps_legacy_wire_bytes`,
`windows_mapping_and_full_width_outcome_forward_unchanged`
(`crates/motor-module/src/started_tests.rs`).

4.3. A path that Windows cannot hold is refused before start: empty, `.` or
`..` components, components ending in `.` or space, control characters or any
of `<>:"/\|?*`, and reserved device names (`CON`, `PRN`, `AUX`, `NUL`,
`COM1`–`COM9`, `LPT1`–`LPT9` and similar), with or without an extension. Tests:
`every_invalid_windows_path_rule_is_refused`,
`windows_backend_every_invalid_path_refuses_before_start_and_a_symlink_never_follows`.

4.4. Two paths that differ only in letter case are refused before extraction.
Test: `windows_backend_case_collisions_are_detected_before_case_insensitive_extraction`.

4.5. A tracked symlink is staged as a regular file whose content is the link's
target. Test: `windows_backend_stages_a_tracked_symlink_as_a_file_holding_its_target`.

4.6. The standard `motor-job` account holds `SeCreateSymbolicLinkPrivilege`
through a SID-specific local-security-policy assignment, not Developer Mode or
administrator membership. Jobs can create file and directory symlinks, including
absolute and UNC targets. Junctions and directory mount points already required
no such privilege. After the Job Object empties, collection runs impersonated as
the job user: it hashes link text and emits zero-payload symlink tar records,
never target bytes. Reparse directories are not traversed, a reparse source root
is refused, and unsupported reparse types fail rather than being followed.
Case-insensitive `target` subtrees remain excluded. The Linux runner saves this
archive as inert bytes plus a validated source-path manifest; it never unpacks
returned links onto the host. Staging still forbids link archive entries. Tests:
`collection_returns_file_directory_and_dangling_links_without_target_bytes`,
`collected_link_text_preserves_windows_absolute_unc_and_long_targets`,
`collected_links_are_only_inert_tar_bytes_on_the_host`, and
`windows_qualification_symlinks_do_not_escape_collection_or_cache` (operator-only).

## 5. What a Windows job may build

5.1. The Windows runner does not run Cargo on the host for production
preparation. As SYSTEM, it reads the copied Cargo.lock, downloads the raw
crates.io index records and each locked `.crate` archive from the allowlisted
index/static crates.io hosts, and checks archive SHA-256 values against the lock
before cache publication. The persistent per-Ally cache contains one verified
archive per name/version and one raw index record per crate. Each job receives a
local registry plus a runner-written Cargo-home source replacement; Cargo
fetch/build then runs only inside the offline VM. Tests:
`windows_backend_rejects_unsupported_manifests_but_accepts_cargo_config`, the
local-registry cache tests, and the operator-only `-LocalRegistryOnly` proof.

5.2. A workspace without a root Cargo.lock skips local-registry preparation and
can start a job without Cargo dependencies. When a lockfile is present, crates.io
registry packages must have a locked checksum. Git dependencies must be present
in the job's uploaded bundles
and are rewritten to their local mirror inside the VM. Before the caller command,
the unprivileged guest job runs locked Cargo fetches for transferred workspaces
with lockfiles, using only file-protocol Git rewrites and the staged local
registry. These fetches temporarily disable Cargo's offline switch: Cargo refuses
even a local Git rewrite until its own `git/db` has the locked commit. The VM
still has no network adapter. A nested folder counts as its own workspace when
its manifest declares `[workspace]` or no enclosing manifest does; a package
inside an enclosing workspace, such as a vendored crate wired in through
`[patch]`, is skipped even when it carries a lockfile. Nested fetch failures warn
without suppressing the caller command; any missing required dependency then
fails that offline command.
The caller command retains `CARGO_NET_OFFLINE=true`. Test:
`tagged_git_mirror_reaches_cargo_build_offline_locked`. Path dependencies must
resolve inside the transferred snapshots. An alternate registry, undeclared Git
source, or outside path dependency is refused before VM start with its source
named. A repository's own `.cargo/config.toml` is allowed: Cargo's project config
has higher precedence than the runner's Cargo-home source replacement, so a repo
may use its own vendored or replacement source. Caller Cargo commands remain offline, and
`--locked` keeps Cargo.lock unchanged and verifies package checksums. Test:
`windows_backend_rejects_unsupported_manifests_but_accepts_cargo_config` and the
operator-only local-registry qualification. Tests
`windows_backend_without_lockfile_starts_without_preparing_local_registry` and
`windows_backend_with_lockfile_prepares_local_registry_before_start` cover the
optional-lockfile dispatch through job start. When preparing a root lockfile,
nested Cargo.lock files are eligible only when both the lockfile and its
Cargo.toml are tracked regular files; malformed nested locks are still skipped.
The guest accepts absent runner Cargo/Git configuration for non-Cargo snapshots
without inheriting service Git configuration. Test:
`non_cargo_workspace_needs_no_local_registry_config`.

5.3. Only the snapshot (`m/`) and selected Cargo-home members (`config.toml`,
`local-registry/`, bundled `git-mirrors/` and its rewrite manifest) enter the VM,
as a tar stream over the agent channel. The guest's Cargo home is the job user's
profile `.cargo` directory. Tests:
`windows_backend_tar_contains_only_m_and_selected_cargo_home_members` and the
Git-bundle rewrite fixture in `crates/motor-winagent`.

5.4. `prepare` (workspace preparation without a command) is not supported on a
Windows instance and is refused before any work. Background warm builds do not
run there. Tests: `windows_prepare_is_refused_before_validation_reservation_or_filesystem_work`,
`windows_weights_are_fixed_and_warm_builds_and_caller_catalog_are_disabled`.

5.5. Offline Bun install. Local `.tgz` and `.tar.gz` dependencies are supported
when the tarball is a tracked file inside the project directory and its
`bun.lock` entry includes a matching SHA-512 integrity hash.

## 6. Exit status

6.1. A Windows job that exits ends with outcome `windows_exit` and the full
unsigned 32-bit value from `GetExitCodeProcess`, not a Linux-style exit code
or signal. Crashes carry their NTSTATUS (for example `0xC0000005`); a code with
both top bits set is an NTSTATUS failure. Tests:
`windows_backend_streams_collects_and_preserves_full_width_status_at_wire_seam`
(checks 0, 256, `0x7FFFFFFF`, `0xFFFFFFFF`, `0xC0000005`),
`roundtrip_and_full_width_exit_status` (`crates/motor-winagent/src/lib.rs`),
`windows_qualification_full_width_and_ntstatus_crash_round_trip` (operator-only).

6.2. Older callers that do not know `windows_exit` decode it as an unknown
outcome and must treat it as `outcome_unknown`, never as proof that nothing ran.
Source: `Outcome::WindowsExit` in `cortexkit-exec-remote-types`.

6.3. A cancelled command is terminated with `0xC000013A`; the terminal record
says `killed: cancel` or `killed: deadline`. Not covered by a portable test;
`windows_qualification_cancel_kills_detached_grandchild` (operator-only)
exercises cancel.

6.4. Once the runner has received the exit code, a later failure (collecting
changes, dismounting the cache, stopping the VM) does not change it. If the VM
fails before reporting an exit code, the outcome is `outcome_unknown`. Tests:
`windows_backend_missing_exit_is_unknown_but_post_exit_failures_preserve_status`,
`windows_backend_missing_dismount_reply_preserves_command_exit_and_discards_cache`.

## 7. Start, cancel and restart

The Hyper-V job VM has 4 vCPUs. Its memory is set per machine at install time:
8–16 GiB in 1 GiB increments (default 8 GiB). An update keeps the installed
value unless the operator supplies `-MemoryMiB`. Jobs cannot choose the VM's memory.
A minimum memory request selects a runner; it does not resize the VM.
The job VM has a fixed 16 GiB page file, so memory above the VM's RAM pages to disk.

When a job states more memory than any answering Windows runner's VM has, and
at least one runner doesn't answer, the job keeps waiting until its queue limit,
because the runner that doesn't answer might fit. Progress names the requested
MiB and, for each runner, the memory its VM has or that it didn't answer. Until
ck-motor sends the job to a runner, `ck motor attach --status` reports it as
`queued`, with the same details in `waiting_on`. If the queue limit runs out,
the `queue_wait_exceeded` refusal repeats what the job was still waiting for,
after "at the queue wait limit:".

Before creating a Hyper-V job VM, the runner checks that the host has enough
available physical memory for the configured VM RAM plus 1 GiB for the host.
If memory is short, the job stays queued with `waiting_on=host_memory` and
reports the available and needed MiB. The runner checks again on the next
dispatch pass. If the queue-wait limit expires first, the job is refused before
start. The job never ran, so it is safe to resubmit.

7.1. The runner writes the `started` record to disk before it releases the
command in the guest. If that write fails, or the job is cancelled while the VM
boots, the command never runs. Tests:
`windows_backend_started_write_failure_destroys_unreleased_vm_and_dispatches_next`,
`windows_backend_cancel_during_boot_never_releases_command`,
`windows_backend_withdrawal_during_boot_destroys_prepared_vm`.

7.2. A command may run silently for as long as its timeout allows; there is no
agent inactivity deadline while it runs. Boot, transfer, collection and
shutdown each have bounds. Cancel never waits for the guest to answer. Tests:
`windows_backend_silent_commands_have_no_agent_deadline_and_cancel_never_waits_for_agent`,
`windows_backend_pre_start_bounds_and_untrusted_frames_refuse_and_clean_up`.

7.3. A started Windows job cannot be reattached after a runner restart. The
restarted runner stops the VM and ends the job as `outcome_unknown`; a deploy
therefore waits for started Windows jobs to finish. Tests:
`windows_reconcile_stops_orphan_units_and_uses_windows_names_for_status`,
`windows_started_unit_backed_job_keeps_drain_waiting`,
`windows_qualification_runner_sigkill_reconciles_boot_and_started_jobs` (operator-only).
See [drain-and-rollback.md](drain-and-rollback.md).

After a job VM is removed, the runner keeps the guest logs it collected from
that VM for 72 hours, then deletes them; logs of a job the runner still holds
are kept.

## Cache disks

Each workspace has its own dynamically expanding 100 GiB build-cache disk, attached to the VM as a
second drive with the serial `motor-cache`; the guest mounts it at `C:\t\`
and junctions the workspace's `target` directory to that same volume root.
Existing smaller disks remain usable and are not resized. Tests:
`windows_backend_new_cache_is_100_gib_and_existing_disks_are_not_resized`,
`windows_backend_hyperv_cache_is_100_gib_and_usage_query_never_mounts`.
Unless the caller sets `CARGO_TARGET_DIR` (case-insensitively), the agent defaults
it to `C:\t`, keeping MSVC linker output paths short even for a long checkout.
Default builds still persist on that workspace's cache disk, and reading
`target/debug/...` in the checkout still works through the junction. Likewise,
`return_paths` can collect files under `target/` through the agent's own junction
only. Other links or junctions, including those beneath `target/`, are refused.
This exception does not cover a caller-set `CARGO_TARGET_DIR` elsewhere. The environment
default overrides Cargo's `build.target-dir` configuration; a caller environment
value or Cargo's `--target-dir` selects a different path. Tests:
`job_target_dir_defaults_to_short_cache_mount`,
`caller_target_dir_wins_case_insensitively`, and
`windows_qualification_baseline_machine_wide_toolchain_and_msvc_build`
(operator-only for the last test).

The same cache volume is also available as the drive `T:\`.
A job that needs a build folder with no reparse point in its path can set
`CARGO_TARGET_DIR` to a folder on `T:\`, such as `T:\cargo-target`.
The checkout's `target` junction still points to `C:\t`, and both paths show
the same volume with the same permissions.

A disk is keyed by the workspace, the baseline name
and the toolchain version, so a new baseline or toolchain starts cold.

The host creates a new disk empty. On its first use the guest agent rechecks
the disk's serial, that Windows does not run from it, and that it is RAW, then
writes a GPT with one Basic Data partition through native disk IOCTLs and
quick-formats it NTFS with `format.com`, all within the 30-second
`InitializeRaw` step. It never initializes a disk that already has a partition
table. A disk whose initialization stopped part-way therefore fails the job's
preparation, and like any failed preparation the host discards it, so the
workspace's next job starts on a new disk. Tests:
`formatter_refuses_every_initialized_layout_including_interrupted_ones`,
`stranded_partition_without_ntfs_volume_is_refused_not_reformatted`,
`natively_initialized_layout_passes_the_reuse_checks`,
`windows_backend_interrupted_cache_initialization_discards_disk_and_next_job_recreates_it`.

A disk is kept for the next job only when the command reached a known outcome
(any exit code counts), the guest dismounted the disk cleanly, and the VM unit
exited normally. Otherwise the disk is discarded. Even after a clean job, the
host discards a disk whose container has allocated at least 90% of its virtual
capacity, logging the workspace's cache-key hash and the allocated and virtual
sizes. After stopping the VM, the host reads container metadata without mounting
the cache: `Get-VHD`'s `FileSize` and `Size` on Hyper-V, or `qemu-img info`'s
`actual-size` and `virtual-size` on QEMU. The comparison uses the disk's actual
virtual capacity, including for existing smaller disks. It is a conservative
rule, not a measurement of guest free space: dynamically expanding disks do not
shrink when guest files are deleted, so a disk that was once nearly full can
start cold even after files were removed. If size information is unavailable,
the host keeps an otherwise clean disk as before. The next job after a discard
starts on a fresh disk. Tests:
`windows_backend_nearly_full_cache_is_discarded_and_next_job_recreates_it`,
`windows_backend_unreported_cache_size_keeps_clean_disk`,
`windows_cache_container_allocation_threshold_uses_virtual_size`.
Disks are evicted least
recently used under disk pressure, never while attached or recently used.
Tests: `windows_cache_key_includes_baseline_name_and_toolchain`,
`windows_cache_reuse_requires_clean_dismount_normal_exit_and_known_outcome`,
`windows_reconcile_discards_marked_disks_but_keeps_unattached_disks`,
`windows_pressure_is_lru_and_never_evicts_marked_recent_or_owned_disks`,
`windows_qualification_cache_isolation_and_hard_cancel_discards_disk` (operator-only).

Two workspaces never share a disk, but jobs in the same workspace do: a job can
leave files in the cache that the next job in that workspace reads.

The agent grants the empty physical `C:\t` folder before mounting the cache.
Only a newly formatted volume may receive the inheritable job-SID Modify ACL;
SYSTEM never repairs ACLs recursively on a reused, job-populated tree. If its
exact grant is missing, the agent reports `cache_grant_missing` without changing
the tree. The host stops the failed VM, discards the cache, logs the workspace's
cache-key hash, and retries preparation once on a fresh disk before opening the
execution gate. A second failure refuses the job, not a third boot. Dismount uses
the volume GUID, never the mutable workspace junction or `C:\t` pathname; the
mount folder is left in the disposable OS overlay. Tests:
`reused_cache_missing_grant_never_updates_acl`,
`mount_folder_refuses_links_and_nonempty_directories`,
`privileged_dismount_never_resolves_the_job_mount_folder`,
`windows_backend_missing_cache_grant_discards_and_retries_once_before_start`, and
`windows_backend_missing_cache_grant_on_retry_refuses_without_third_boot`.
