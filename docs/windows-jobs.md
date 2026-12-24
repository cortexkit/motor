# Contract: Windows jobs

Remote Builds runs Windows jobs through the broker on registered Windows hosts.
A native `motor-runner` instance started with `--backend windows-vm` runs each
job in a fresh, disposable Hyper-V VM. This contract describes how to request a
Windows job and what the VM provides. The [native runner guide](../script/windows-runner/README.md)
covers the Hyper-V release and image; the [wire protocol](wire-protocol.md)
defines the runner records named here.

Tests in `crates/motor-runner/src/tests/windows_backend.rs` and
`windows_instance.rs` drive the production host code against a fake systemd
and a fake guest agent; they run in the portable suite on Linux. Tests named
`windows_qualification_*` (`crates/motor-runner/src/tests/windows_operator.rs`)
boot the real image and are operator-only.

## 1. Requesting Windows

1.1. A request selects Windows with `platform: "windows"`. An absent platform
means Linux. Test: `run_platform_uses_shared_tags_and_preserves_unknown_values`
(`crates/motor-protocol/tests/it/platform_contract.rs`).

1.2. `ck-motor` asks the broker for a `windows-x64` lease. The broker selects a
registered host allowed for the caller's account, and `ck-motor` connects to
`motor-host` over pinned TLS. The host checks the lease and its account allowlist
and relays the job to its local `motor-runner`. Remote Builds has no SSH route
for Windows jobs and does not send them to Linux overflow sandboxes.

1.3. The lease and Run use 4 vCPUs, whatever `vcpus` the request asks for. That
is what every Windows job books and pays for, even on a machine that gives its
job VM more processors (see [section 7](#7-start-cancel-and-restart)). With `memory_sizes` on (the default), a request may state a minimum `memory_mib`
(CLI: `--memory` in GiB). The lease requests that size, rounded up to whole GiB,
and at least 8192 MiB. Requests above 16384 MiB are refused before upload. The job gets the host's fixed VM;
requesting more memory does not resize it. The module surfaces the broker's
`platform_unsupported` or `no_host_fits` refusal before upload rather than
retrying at a smaller size. Temporary capacity waits use the job's queue budget.

1.4. The Windows runner advertises `windows` in its `hello`. Each runner
instance serves exactly one platform and refuses a request for
any other platform, including an unknown one, with `platform_unsupported` and
`ran: none`, before every other admission check, and records the refusal
durably. The refusal detail names the requested and the served platform. Tests:
`platform_refusal_precedes_ordinary_admission_checks`,
`platform_refusals_are_durable_no_start_terminals`,
`platform_wire_refusal_names_requested_and_served_platforms`
(`crates/motor-runner/src/tests/platform.rs`).

### Host installer

The native Windows installer (`script/windows-runner/install.ps1`) takes
`-Accounts`, `-Endpoint` and `-HostId` and installs `motor-host.exe` from the
verified bundle as the `MotorHost` service under `NT SERVICE\MotorHost`. It
configures the service SID and matching local jobs, events, and admin pipes on
`MotorHost` and `MotorRunner`. The runner checks the connecting service SID;
the host checks that the running `MotorRunner` service owns the pipes. The
installer generates host signing and TLS keys on first install and prints the
broker registration line and the per-job VM ceiling. See [Installing the runner](runner-install.md#macos-and-windows-hosts).

Run the installer from elevated Windows PowerShell, not as SYSTEM. On first
install it sets its process token's default owner to `BUILTIN\Administrators`
before creating host state. It creates `MotorHost` before setting the virtual
account (without a password argument) and enabling the unrestricted service SID.

If an install fails and a retry reports `Root already exists`, save any evidence
you need and check `C:\ProgramData\MotorRunner\installation.json` for
`provision_root`. Move that directory aside if recorded, run the
[owned uninstaller](../script/windows-runner/README.md#one-removal), and then move
the provisioning root back before retrying. Uninstall deletes an incomplete
`MotorHost` registration only when its service command matches the installer;
it disables a complete registration and retains its keys and journal for reinstall.
A reinstall that retains the MotorHost journal also carries forward the
runner's lifecycle event counter.

The `MotorHost` service writes logs to `C:\ProgramData\MotorHost\motor-host.log`
and keeps one rotated file (`motor-host.log.1`), at most 10 MiB each.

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

While a hold is pending, a new job may use a free VM slot only if its time
limit plus a setup allowance fits before the latest deadline of the running
jobs, which all need explicit time limits. `motor-host` reports the runner's
finish-by time as `accept_until_ms`. A granted hold alone reports zero free
capacity without marking the host as draining. If a placement races a granted
hold, it can be refused before upload as a retryable capacity error. Accepted
work finishes normally.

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
`hold-directories-refuse-reparse-points`.

## 2. Platform echo

2.1. A Windows instance echoes `platform: "windows"` in `accepted`. A Linux
instance's `accepted` omits the field, so older callers see unchanged bytes.
Tests: `platform_wire_echo_and_linux_hello_preserve_the_served_platform`,
`accepted_platform_echo_is_optional_and_round_trips`,
`linux_run_omits_platform_and_forwards_linux_echo`.

2.2. If a Windows request is accepted without a matching Windows echo, `ck-motor`
cancels the job, forwards the acceptance, and follows it to its terminal record.

2.3. Attach, cancel and status after a `ck-motor` restart use the job's persisted
broker placement to reach the same job. Reattaching to a placed job does not
start another execution.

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
user, through Git Bash (`bash -c`), inside a Windows Job Object that
is killed as a whole on cancel. The guest agent refuses an elevated token. Test:
`windows_qualification_cancel_kills_detached_grandchild` (operator-only).
The command reaches Git Bash unchanged, including backslashes in quoted heredocs.
`BASH_EXECUTION_STRING` contains the fixed wrapper rather than the submitted
command, and xtrace enabled at startup also logs the `eval` of the full command.

When the runner asks for the exit codes of a pipeline
([job-isolation.md](job-isolation.md#4-processes), 4.5.1), the agent starts the
command in a Bash of its own instead of `eval`, because `eval` replaces
`PIPESTATUS` with its own status. The wrapper replaces itself with that shell, so
output, exit status and the shell's name in error messages stay the same;
`BASH_EXECUTION_STRING` then holds the submitted command, and `set -x` lines start
with `+` rather than `++`. The recorder and the record lie in
`C:\ProgramData\MotorPipestatus`. The job account can read the recorder and
overwrite the record's contents but can replace neither. The agent reads the
record after the Job Object is empty. Tests:
`a_recorded_launch_behaves_like_an_ordinary_one_and_records_the_pipeline`,
`a_recorded_launch_names_the_recorder_only_on_the_command_line`
(`crates/motor-winagent/src/environment.rs`); on a Windows machine with Git,
`script/windows-vm/test_pipestatus.ps1` checks the same launches in Git Bash.

Because Git Bash runs the command, it converts any argument that looks like a
POSIX path before starting a native Windows program. A Windows switch such as
`/c` is such an argument: `cmd /c "echo hi"` reaches `cmd.exe` as `C:/` and
opens an interactive `cmd` that prints its banner and exits. Write the switch
with a doubled slash (`cmd //c "echo hi"`), turn conversion off for that
command (`MSYS_NO_PATHCONV=1 cmd /c "echo hi"`), or use PowerShell
(`pwsh -NoProfile -Command "..."`). Not covered by a test.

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

`MOTOR_PIPESTATUS=1` among the variables the runner sends is a request to the
agent, not a variable for the job: it asks for `pipestatus` in the agent's exit
message, and is sent only when the command contains a `|`. The agent acts only on
that exact value and never passes the name on. The request exists because runners
and guest images are updated separately. An older runner refuses an exit message
with a field it does not know and would lose the job's result; it also never sends
the request, so it never gets the field. An older agent passes the variable to the
job and reports nothing. The agent protocol version is unchanged. Tests:
`only_the_exact_request_for_a_piped_command_asks_for_a_record`
(`crates/motor-winagent/src/pipestatus.rs`),
`windows_backend_reports_the_exit_codes_of_a_pipeline_it_asked_for`
(`crates/motor-runner/src/tests/windows_backend.rs`).

The initial native `PATH` puts Rust's `cargo\bin`, Git's `cmd`, the installed
Git `ucrt64\bin` (or `mingw64\bin`), Git's `usr\bin`, and PowerShell 7 before
Windows' machine-then-user `PATH`. Equivalent case-insensitive path entries are
deduplicated, keeping the first; managed tools win executable-name conflicts.
So a bare name that both Git and Windows provide resolves to Git's GNU tool,
even from `cmd //c`: `timeout`, `find`, `sort` and similar take GNU arguments.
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
`ck-motor` forwards it unchanged, except on Windows, where it translates the
output itself and omits the mapping (see
[Windows folders](module.md#windows-folders)). Linux jobs omit the field. Tests:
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
before cache publication. The runner's persistent cache contains one verified
archive per name/version and one raw index record per crate. Each job receives a
local registry plus a runner-written Cargo-home source replacement; Cargo
fetch/build then runs only inside the offline VM. Tests:
`windows_backend_rejects_unsupported_manifests_but_accepts_cargo_config`, the
local-registry cache tests, and the operator-only `-LocalRegistryOnly` proof.

5.2. Preparation checks the main checkout's root workspace and the nested
workspace containing the job's working directory, if any. This includes their
members and transitive path dependencies. Path dependencies must have tracked
manifests inside the transferred snapshots, crates.io registry packages must
have locked checksums, and locked Git dependencies must be in the job's uploaded
bundles. A job with no Cargo lockfiles in its prepared workspaces can start
without a local registry.

On the Windows runner, `.cargo/config` and `.cargo/config.toml` at the working
directory, at either workspace root, or at their ancestors in the checkout may
not define sources or registries that override the runner's Cargo-home config.
Other repository Cargo settings, such as `[build]`, are allowed. The Linux/QEMU
host fetch runs outside the snapshots and does not load their Cargo configs.

Other nested workspaces in the main checkout with a tracked `Cargo.toml` and
`Cargo.lock` are prepared when they pass the same checks, including the Cargo
source config checks that apply at their root on the Windows runner. A failure
skips that workspace with a warning instead of refusing the job. A sibling crate
can be a path dependency, but preparation does not fetch a sibling checkout's
own workspaces or lockfiles.

When Git bundles are present, the unprivileged guest runs locked Cargo fetches
for the prepared workspaces before running the caller command. These fetches use
file-only Git rewrites and the staged registry, temporarily disabling Cargo's
offline switch so it can fill `git/db` from the local mirrors. The VM still has
no network adapter. The caller command retains `CARGO_NET_OFFLINE=true`; Cargo
fails there if it needs a dependency that was not prepared. `--locked` keeps
`Cargo.lock` unchanged and verifies package checksums.

5.3. Only the snapshot (`m/`) and selected Cargo-home members (`config.toml`,
`local-registry/`, bundled `git-mirrors/` and its rewrite manifest, and the
prepared Cargo manifest list) enter the VM,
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

The size of the Hyper-V job VM is set per machine at install time. Memory is
8–16 GiB in 1 GiB increments (default 8 GiB). An update keeps the installed
value unless the operator supplies `-MemoryMiB`. Jobs cannot choose the VM's memory.
A minimum memory request selects a runner; it does not resize the VM.

The VM has 4 processors by default. The operator can give it up to 16, but no
more than the host's logical processors, with `-VmProcessors` (`vm_processors`
in `vm.toml`). The extra processors are the machine's own idle capacity, lent to
the job that runs. A job still books and pays for 4 vCPUs: the runner's status,
the capacity advertised to the broker, slots and billing don't change. Tests:
`supported_counts_reach_the_control_script`,
`counts_outside_the_range_or_above_the_host_are_refused`
(`crates/motor-runner/src/windows/processors.rs`),
`a_windows_job_books_four_vcpus_on_a_vm_with_more_processors`
(`crates/motor-runner/src/tests/tenant_local_vm.rs`).

`CARGO_BUILD_JOBS`, `RUST_TEST_THREADS` and `NEXTEST_TEST_THREADS` default to the
number of processors the VM has, but to no more than one per 1,536 MiB of its
memory: 4 on 4 processors with 8 GiB, 5 on 8 processors with 8 GiB, and 8 on 8
processors with 12 GiB. A value the job sets itself wins. Tests:
`default_uses_every_processor_that_memory_allows`
(`crates/motor-winagent/src/parallelism.rs`),
`defaults_only_fill_missing_merged_values_and_request_duplicates_are_rejected`
(`crates/motor-winagent/src/lib.rs`).

The job VM has a fixed 16 GiB page file, so memory above the VM's RAM pages to disk.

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

7.3. Stopping `MotorHost` detaches relays that cannot finish within its stop
deadline without stopping `MotorRunner`. After `MotorHost` restarts, a caller
can reattach to the same job. A restart of **`MotorRunner`** is different: it
stops orphaned VMs, and a started job that loses its VM ends as `outcome_unknown`.
A runner deploy therefore waits for started Windows jobs to finish. Tests:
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
