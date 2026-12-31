# Contract: job isolation

This contract states what a job can see and do on the runner: its filesystem,
its network, the account it runs as, and its limits. Linux jobs run in a
transient systemd service inside a hosted server VM or Boat sandbox; Windows
jobs run in a fresh virtual machine, covered in [windows-jobs.md](windows-jobs.md). The threat model
built on these rules is in [SECURITY.md](../SECURITY.md).

The code is `crates/motor-runner/src/isolation.rs` (the sandbox and its
`systemd-run` command), `isolation/privilege.rs`, `systemd.rs`, `network.rs`
and `network_linux.rs`. Each rule names the test that proves it. Tests whose
names start with `isolated_` are operator-only: they start real sandboxes and
run in the [server gate](server-gate.md), not in hosted CI. The others run in
the portable suite.

## 1. When isolation applies

1.1. `motor-runner serve` on Linux always isolates jobs. A missing prerequisite
(the `motor-job` account, ACL tools, delegated `sudo` rules, namespace or mount
support) refuses startup or the job; a job never falls back to running as the
runner's own account. Source: `crates/motor-runner/src/main.rs`
(`config.isolate_jobs = cfg!(target_os = "linux")`). Tests:
`host_backend_refuses_isolated_launch_without_prepared_sandbox`
(`crates/motor-runner/src/backend_tests.rs`) for the launch path; the startup
refusal for each missing prerequisite is not covered by a test.

1.2. `Config::new` without that flag uses an in-process backend for tests. It
is not an isolation boundary.

## 2. Accounts

2.1. Every foreground job runs as `motor-job`, a dedicated non-root,
non-administrative account without a login shell. Test:
`isolated_host_backend_launch_runs_in_motor_job_service_with_022_umask`.

2.2. The runner's service account is distinct from `motor-job`. Caller code
never runs as the service account.

2.3. A job has no passwordless `sudo`. Test: `isolated_job_has_no_passwordless_sudo`.

2.4. A job runs with `NoNewPrivileges=yes` and an empty capability bounding
set, so setuid binaries and file capabilities give it nothing. Test:
`isolated_job_runs_with_no_new_privileges`.

2.5. In job VMs and on Boat, the package managers that install a project's
JavaScript dependencies run as `motor-setup`. This account has no login and
shares no group with the runner or with `motor-job`. A runner that is root
refuses to start on a machine without it, so a new runner needs an image that
has the account. See 3.6.1.

## 3. Filesystem

### Read-only source

On Linux, regular files in the source snapshot are immutable while the command
runs. The snapshot holds the caller's tracked files and also its untracked files
that no ignore rule excludes ([snapshot-contents.md](snapshot-contents.md), rule
2.2), so a scratch copy of the source left untracked in the checkout is
immutable too; copy it under `$TMPDIR` to edit it. Writing them in place,
removing them, renaming another file over them, and changing their times or
permissions all fail immediately. Build outputs, temporary files, files the job
creates, and `node_modules` directories prepared by the runner stay writable. A tracked file explicitly named in `return_paths`
stays writable so it can be regenerated and returned. Tracked symlinks are not
sealed. Renaming a parent folder is still possible: a command can move it aside
and create replacement files under the old path; `workspace_changes` reports
those changes. Windows and macOS jobs get the same protection by other means. On
macOS the host marks the workspace's files immutable before the VM starts, and
siblings are read-only shares. On Windows the guest agent denies the job account
writes and deletion through file permissions, in the workspace and in siblings.
On both, snapshot files below a `node_modules` folder stay writable; on macOS so
do those below a `target` folder.
The sandbox has its own empty root directory (`RootDirectory=`) with only the
paths below bound in. `ProtectSystem=strict`, `ProtectHome=tmpfs`,
`PrivateTmp=yes`, `PrivateDevices=yes` and `ProtectProc=invisible` apply on top.

| Path inside the job | Access | Source |
| --- | --- | --- |
| The workspace, at the caller's absolute path (and the fixed path when enabled; see 3.9) | Read-write | The runner's checkout of the snapshot |
| The workspace's `.git` | Read-only | Same checkout |
| Each sibling, at its own absolute path (and next to the workspace under its directory name) | Read-only | Its immutable per-commit sibling snapshot; the host checkout only in legacy in-place mode |
| `/run/motor/target` and the per-workspace target path | Read-write | The workspace's private build output |
| `/motor-home` (`HOME`), with a private `CARGO_HOME` at `/motor-home/cargo` | Read-write | Per-job directory |
| `/motor-home/cargo/registry`, `/motor-home/cargo/git` | Read-only | The shared Cargo registry and Git sources |
| `/tmp` (`TMPDIR`, `TMP`, `TEMP` point at `/motor-home/tmp`) | Read-write | Per-job directory |
| `/dev/shm` | Read-write, private tmpfs with mode `1777`, `nosuid,nodev`, and a size cap equal to `MemoryMax` (executable, matching the host mount) | Per-job `TemporaryFileSystem=` mount |
| `/usr`, `/bin`, `/lib`, `/lib64`, the shared Cargo `bin`, the rustup home, Bun's `bin` if present | Read-only | Host toolchains |
| `/etc/passwd`, `/etc/group`, `/etc/nsswitch.conf`, `/etc/ld.so.cache`, `/etc/alternatives`, `/etc/ssl/certs`, `/etc/ssl/openssl.cnf`, `/etc/fonts`, `/etc/java-21-openjdk` (each if present) | Read-only | Host files. Fontconfig's cache goes under `HOME` |
| `/etc/hosts` | Read-only | Generated; see 3.5 |
| `/etc/machine-id` | Read-only | Generated: the job's id without dashes, so it differs from job to job. Test: `isolated_job_has_a_machine_id_of_its_own` |
| `/motor-tools` | Read-only | Compiler wrapper, build-slot supervisor and, for a command with a `\|`, the pipeline recorder (4.5.1) |
| `/motor-slots`, with its existing lock files writable | Read-only directory | Shared build-slot locks, when the build-slot supervisor is in use |
| `/etc/resolv.conf` | Read-only, outbound jobs only | Generated; see 6.3 |
| `/motor-output/{stdout,stderr,exit,cache-stats,pipestatus}` | Write to existing files only | The job's durable output |

Sibling snapshot paths may be in a different allowed workspace root. The
runner authorizes their resolved destinations just as it does the workspace;
neither nesting nor colliding worktree aliases are supported. The mount remains
at exactly the supplied canonical path, with a read-only worktree alias.
Operator test: `isolated_snapshot_sibling_in_another_allowed_root_is_read_only_at_its_path`.

Source: `Sandbox` construction in `crates/motor-runner/src/isolation.rs`.
Test for the command shape: `systemd_job_command_preserves_shell_source_and_forces_private_tmp`.
The complete mount list is not covered by one test; the
`systemd_job_command_enforces_recorded_cpu_set_and_memory` test asserts that
`/dev/shm` is sized to `MemoryMax`, and the rules below name tests for other
properties.

Boat sandboxes and Linux job VMs use the workspace-local build output.
Go uses `target/.go` as `GOPATH`, with `build` as `GOCACHE` and `pkg/mod` as
`GOMODCACHE` under it. The job creates its own caches, including for nested
modules. Its Git ignore file excludes `/target/.go/` so Go's version stamp
does not report a source change just because the cache was populated.
The runner sets `GOMAXPROCS` to the job's processor count, or all processors on an
overflow machine. `GOTOOLCHAIN=local` selects the installed compiler.
Tests: `go_caches_stay_in_the_checkout_build_folder_even_without_a_root_manifest`,
`a_boat_job_defaults_to_every_core_of_its_machine`, and
`git_ignores_the_go_cache_but_not_other_untracked_files`.

A Rust job builds in the fixed `CARGO_TARGET_DIR=/run/motor/target`, bound to
the workspace target folder. Ordinary jobs can use the configured remote
compile cache; see [compile-cache.md](compile-cache.md).

Linux Rust jobs also get
`CARGO_BUILD_BUILD_DIR=/run/motor/target/bd/{workspace-path-hash}`. Cargo expands
the template to give each workspace path its own intermediate outputs under
`target/bd/<hash>/<profile>/`. Final binaries stay in `target/<profile>/`.
A copy built at another path gets its own intermediates, and a later build in
the checkout copies its own final binaries back into the target folder. The
opt-in fixed path in 3.9 gives a repository's worktrees the same Cargo path
without sharing a writable checkout or build folder.

Build-folder cleanup understands Cargo v1 (including 1.99) and v2 (1.100).
On v1 it reads dep-info in `<profile>/deps/`; on v2 it reads
`<profile>/build/<package>/<hash>/out/`. A folder is removed as foreign only
when dep-info proves it belongs to neither the checkout nor its siblings;
unknown or unreadable evidence keeps it. The legacy one-time migration leaves
v2 and mixed-layout profiles intact. The stale-unit sweep keeps each v2 hash
directory indivisible, including fingerprints and build-script state. See
[compile-cache.md](compile-cache.md#fixed-checkout-paths) for tests.

A build script that runs a nested Cargo in the same workspace inherits this
variable. `--target-dir` does not move a build folder that
`CARGO_BUILD_BUILD_DIR` sets, so the nested Cargo uses the outer build's
folder and waits on the lock the outer Cargo holds, until the job's time
limit. Remove the variable from the nested command's environment (in Rust,
`Command::env_remove("CARGO_BUILD_BUILD_DIR")`), so its build folder follows
its own `--target-dir`. Not covered by a test.

Trusted Cargo source preparation uses a different lock domain from sandbox
builds: the shared Cargo home's package-cache locks. When an attempt times out
or fails after reporting a package-cache lock wait, the runner adds a bounded,
best-effort holder snapshot to its log and setup failure detail. It matches each
lock file's device and inode against `/proc/locks`, excludes blocked contenders,
and records holder PID, truncated command, cgroup and process start identity.
URLs in those commands are redacted before truncation. Process age is not lock
hold duration. The runner rechecks process start identity and lock ownership to
avoid attributing an exited PID's lock to a replacement process; unavailable or
vanished evidence reports `holder unknown` and is never itself an admission
failure. A helper whose cleanup cannot be confirmed stopped is a fatal setup
error naming its unit, not permission to launch an offline retry beside it.

3.1. A job cannot read the runner's state, mirrors, other workspaces or other
jobs' sandboxes. Tests: `isolated_job_cannot_access_runner_or_other_jobs` and
`isolated_jobs_receive_private_shm_that_disappears_after_they_end` (operator-only).

3.2. A job can read shared registry sources but cannot write them. Tests:
`isolated_job_can_read_0640_shared_registry_crate_after_preparation` and
`isolated_job_cannot_write_shared_registry`.

A fetch that is stopped or whose machine ends can leave a crate archive that is
only partly written, and Cargo takes such a file as complete. The runner therefore
writes a mark before each fetch and removes it once the new archives are safe on
the disk. If it finds the mark of a fetch that never ended, it checks all archives
once before the next fetch and empties the broken ones, so Cargo downloads them
again. Test: `a_fetch_that_ended_with_its_machine_has_all_archives_checked_once`
(`crates/motor-runner/src/isolation/cargo_fetch.rs`).

3.2.1. Sibling snapshots stay on the checkout's disk for later jobs. A job sees
them through read-only mounts, they belong to the runner's account, and the job
account can only read them. After a crash their contents may be incomplete, so
the first job that uses one checks it in full: its Git objects and every file.

A job's own machine boots once per job. When such a machine ends in an orderly
way, the runner first flushes the disk and then writes `clean-end.json` into its
state directory, which no job can reach (3.1). The mark says that the snapshots
the runner created or checked are whole. The next runner removes the mark before
it prepares anything, and then uses those snapshots without the check. A sibling that changed starts as a copy of its previous version, so
unchanged files keep their times and Cargo doesn't build them again.

A flush inside a job's machine reaches the server's memory, not yet its disk. It
survives the end of the machine, but not a crash or power loss of the server. The
mark therefore names the server's boot, which `motor-host` sends with the attach
request, and counts only in that same boot. It also names the newest job on the
disk, so a mark that an older runner version left untouched doesn't count either.
Without a valid mark, after a restart of the server, with an older `motor-host`
and after a recovery of the disk, snapshots are checked as described above. Tests:
`snapshots_passed_on_by_an_orderly_end_are_neither_checked_nor_lost_as_predecessors`
(`crates/motor-runner/src/sibling_snapshots/store_tests.rs`),
`only_an_orderly_end_passes_the_period_of_the_snapshots_on`
(`crates/motor-runner/src/tests/tenant_per_job.rs`),
`a_mark_counts_only_in_its_server_boot_and_without_jobs_in_between`
(`crates/motor-runner/src/clean_end.rs`),
`a_job_vm_learns_the_boot_of_its_server_if_that_is_known`
(`crates/motor-host/src/jobs.rs`),
`a_recovery_forgets_what_an_orderly_end_left`
(`crates/motor-runner/src/tenant_agent/recovery.rs`).

3.2.2. What a job's machine flushes reaches the memory of the server first. If the
server loses power soon afterwards, files on an idle checkout disk can be damaged
although their job ended in an orderly way. The runner therefore records on the
disk in which boot of the server a job last used it. If the server has started
again since, also after an orderly restart, the next job starts without the
checkouts, build folders, Cargo sources and JavaScript packages of that disk, and
its first build is a cold one. Sibling snapshots stay, because they are checked in
full before use. Git mirrors stay as well: at its start the runner removes refs
whose commit is missing, and a checkout has to match the caller's tree hash. The
mirrors of private Git dependencies are only checked for the commits a job needs,
not for every file. If the server doesn't say which boot it is in, everything
stays. Test:
`only_a_restarted_server_makes_a_disk_lose_its_checkouts_and_caches`
(`crates/motor-runner/src/tenant_agent/paths.rs`).

3.3. A job's files are created with umask `022`, whatever the runner's umask.
Tests: `isolated_job_uses_022_umask_and_creates_755_directories_under_loose_parent`,
`job_process_sets_022_umask_independently_of_daemon` (`platform.rs`).

3.4. A job may change or delete its own workspace files, including in ways that
make its own cleanup fail. It cannot gain mounts or privileges. Changes are not
copied back to the caller. Not covered by a test beyond 2.4 and 3.1.
3.4.1. The workspace's `.git` is read-only: the checkout is reused by later
jobs. It holds the whole history of the commit the caller is on, because a job
can't read the runner's mirror of the repository. The runner packs that history
again only when the caller's commit has changed, not for uncommitted edits.
Test: `a_checkout_that_owns_its_history_is_repacked_only_for_a_new_commit`
(`crates/motor-runner/src/tests/workspace_snapshots.rs`).
Before each job the runner removes everything from the checkout that the snapshot
doesn't hold, except for the top `target` folder. So a build finds only its
snapshot, the packages the runner installs, and the build folder. This includes
ignored files, such as generated source or a `node_modules` that an earlier
command installed. It also holds for a second build of the same commit, and for a
checkout that began as a copy of another one's disk. Checkouts of siblings that
several jobs share in place are left as they are while they match the snapshot.
Test: `a_reused_checkout_holds_only_the_snapshot_and_the_build_folder`
(`crates/motor-runner/src/tests/workspace_snapshots.rs`).
Git commands that only read work; any command that writes the index, refs or objects fails, including `git add`,
`git checkout -- <path>`, `git stash` and `git commit`. A tool that needs a lock
or a scratch file puts it under `$TMPDIR` or the build folder instead. A script
that edits a tracked file and restores it afterwards can save the original
under `$TMPDIR` and copy it back. When it needs Git itself, a private index and
object store work too: set `GIT_INDEX_FILE` and `GIT_OBJECT_DIRECTORY` to paths
under `$TMPDIR`, and `GIT_ALTERNATE_OBJECT_DIRECTORIES` to the repository's
`.git/objects`. Not covered by a test.
Another account owns the checkout, so the job's Git configuration names it and
every declared sibling as `safe.directory`, each with its `.git` folder. Git
then works in them, and `git clone .` works as well. Tests:
`job_git_config_lists_the_workspace_and_both_sibling_mounts_as_safe`,
`job_git_reads_a_sibling_owned_by_another_account_at_its_path_and_alias`
(`crates/motor-runner/src/isolation/tests.rs`).

3.4.2. A job can take access to its files away, so the next preparation of the
checkout repairs it. A runner without root access first gives itself access to
the whole checkout. A root runner doesn't need that: it skips the step if the
last machine of the disk left a valid mark (3.2.1), which it does only after
undoing every source seal it knows of. A checkout whose last preparation didn't
finish always gets the step, because a seal without a record may be the reason.
The runner never relies on anything the job reports. The job account then gets access to the source and installed packages.
In a build folder it already owns, the runner reads the tree once and changes
only files the job doesn't own and directories that others could write. Tests:
`only_root_after_an_orderly_end_needs_no_walk_and_only_for_one_job`
(`crates/motor-runner/src/tests/tenant_per_job.rs`),
`a_target_the_job_owns_is_read_once_and_only_what_differs_is_changed`,
`what_the_runner_wrote_into_a_target_goes_to_the_job` and the operator-only
`isolated_a_target_with_runner_files_is_repaired_and_then_left_alone`
(`crates/motor-runner/src/isolation/target.rs`).

3.5. `/etc/hosts` contains `localhost` and IPv6 loopback names, plus the names
a repository declares in a tracked `.motor/hosts` file. Declared names may map
only to loopback addresses; a public address refuses the job before its sandbox
is created. Tests: `isolated_job_resolves_localhost_to_loopback`,
`isolated_job_resolves_declared_loopback_hosts_including_child`,
`isolated_job_refuses_public_hosts_before_start`, and the parser tests in
`crates/motor-runner/src/isolation/hosts_tests.rs`.

3.6. Only the shared Cargo registry and Git sources, toolchains and system files
above are visible from the host. Package lifecycle scripts never run as the
runner: before the job starts, JavaScript dependencies are installed from
a checked-in lockfile without running their scripts, and Cargo sources are
prepared without running build scripts. A project's pnpmfile isn't run either;
if pnpm refuses the lockfile because of that, the job runs without the
dependencies and a warning says why. Tests: `isolated_nested_javascript_jobs_resolve_offline_and_reuse_trusted_cache`
(`crates/motor-runner/tests/it/javascript.rs`), and the tests in
`crates/motor-runner/src/isolation/javascript_tests.rs`.

3.6.1. A package manager reads files of the repository, and those can make it do
more than install packages. In job VMs and on Boat it therefore runs in a unit
of its own, as `motor-setup`:

- It sees the checkout read-only, at the caller's path. It can write only to the
  `node_modules` folders of the project, of its workspace members and of an
  enclosing workspace that lists the project, and to a package store.
- The store is used again only for an install with the same inputs. It is removed
  once the result itself can be reused. So an install can't change what another
  commit gets, and a changed lockfile downloads its packages again.
- It doesn't see the runner's state, other checkouts, other package caches, the
  Cargo home, `/run` or home folders. A lockfile that names a folder outside the
  checkout finds nothing there, so the install fails and the job runs with the
  usual warning.
- It has no capabilities, can't gain any, and can't open a vsock connection. It
  can reach package registries, but no link-local address, where a cloud provider
  can offer a machine's credentials. The machine's own name server is excepted.
- It gets only the environment variables that select dependencies or tell it how
  to reach a registry.
- It is stopped when half of the disk space is used up that the runner keeps free.
  The job then runs with the usual warning.
- Only one such unit of a runner runs at a time, because processes of one account
  can reach each other. A job whose preparation needs one waits until the last one
  is known to be gone. A cancelled job stops waiting.

Afterwards the runner makes the installed files its own and removes `node_modules`
folders that stayed empty. An install that leaves a file with a second name (a
hard link), a pipe, a socket or a device fails with the usual warning.

npm and pnpm make the target of every `bin` entry executable. For a package that
is part of the checkout, the target is a file of the read-only checkout, so it
keeps the mode that is committed. With npm, a command of such a package runs only
if its file is committed as executable. pnpm starts it through a script and needs
no executable file.

With npm, the install can also write to `node_modules` in a local package that
`package-lock.json` lists packages for. A member of a pnpm workspace that has a
lockfile of its own is installed together with the workspace, not a second time by
itself. pnpm's `virtualStoreDir` and `modulesDir` can't lead out of `node_modules`:
the install then fails with the usual warning.

A project isn't installed, with the usual warning, if the path of its folder or of
a workspace member's folder isn't UTF-8 or has a quote, a colon or a backslash.

A Linux runner that isn't root installs as its own account, without this unit.

Tests: `crates/motor-runner/src/isolation/javascript_confined_tests.rs`,
`crates/motor-runner/src/isolation/javascript_install_tests.rs`,
`javascript_package_store_serves_only_the_same_inputs_and_goes_once_cached`
(`crates/motor-runner/src/isolation/javascript_tests.rs`), and
`confined_helper_gets_its_account_its_walls_and_only_named_variables`,
`confined_units_of_concurrent_preparations_run_one_after_the_other`,
`a_confined_unit_that_may_still_run_holds_back_the_next` and
`stopping_a_preparation_ends_its_wait_for_a_confined_unit`
(`crates/motor-runner/src/sibling_snapshots/helper_tests.rs`). Those named
`hosted_` need a job VM; the runner's README says how to run them.

Cargo preparation starts with `cargo fetch --locked`. On Linux (the build
server and job VMs), only a Cargo error saying the lockfile
needs updating permits one online unlocked fetch. Tenant preparation first
tries its existing offline locked fallback. The unlocked fetch runs on a
runner-owned private reflink copy beside the checkout, excluding top-level
`target/`; symlinks are copied as links. It uses the same Cargo
home, Git routes, empty HOME, disabled compiler wrappers, deadlines and helper
unit as the locked attempt. Snapshot helpers bind the private copy writable
at the checkout's caller path while keeping siblings read-only. The runner
removes the copy on success or failure; it never updates the job's lockfile.
The fallback is skipped when the copy's root manifest or lockfile is a symlink,
or when Cargo would use a workspace root outside the copy; the refusal retains
the locked error and explains the skipped fallback. Other symlinks, including
links to sibling path dependencies, remain links.
The ancestor check is conservative: a package excluded from an enclosing
workspace is still treated as external.
An unlocked failure still refuses setup and reports both fetch errors. Every
other fetch failure does not trigger the unlocked retry. macOS and Windows keep
locked-only Cargo preparation.

For a job with network access, a locked Git dependency that neither the runner
nor the submitting machine can supply is left to the job's own Cargo. If
preparation cannot fetch that dependency, the job starts and its output carries
a one-line warning naming the dependency. Jobs without network access are still
refused before start with the missing dependency named.

The uploaded copies of two Git dependencies are both used even if one address
starts with the other, such as `.../foo` and `.../foo-utils`: Git picks the longer
match. If the longer one has no copy, the shorter one's copy can't be used,
because Git would look for both repositories in it. The job's output, or the
refusal of a job without network access, then names the dependency. Tests:
`copies_whose_addresses_start_the_same_are_both_used`,
`a_copy_hidden_by_a_longer_address_without_one_is_named_to_the_caller`
(`crates/motor-runner/src/tests/git_dependencies.rs`).

Lock files of one checkout, such as a root project's and a nested one's, may
lock the same branch of a Git dependency at different commits. Preparation
serves both from the runner's copy of the dependency, also when the branch was
rewritten between the two updates. Test:
`two_lock_files_with_one_branch_at_two_commits_both_resolve_offline`
(`crates/motor-runner/src/tests/git_dependencies.rs`).

After a successful unlocked fetch, the job's stderr starts with one advisory:

```text
warning: Cargo.lock is out of date with Cargo.toml; dependencies were fetched for the new requirements, but the job's Cargo.lock is unchanged and read-only, like every tracked file. To let Cargo rewrite it in the job (offline works), name Cargo.lock as a returned file (`ck motor run --return-path`, or return_paths); the updated lock then comes back. Otherwise run `cargo update` before submitting.
```

The runner omits the advisory when every stale `Cargo.lock` is one of the job's
returned files.

A project without a root `Cargo.lock`, as many libraries are, takes the same
unlocked fetch and gets no advisory: Cargo writes the file in the job, as it
would on the caller's computer. Test:
`a_project_without_a_lockfile_fetches_on_a_copy_and_needs_no_report`
(`crates/motor-runner/src/isolation/cargo_fetch_tests.rs`).

Tests: `stale_locked_fetch_runs_exactly_one_online_unlocked_fetch_on_a_copy`,
`other_fetch_failures_and_successful_offline_fallback_never_unlock`,
`failed_unlocked_fetch_reports_both_errors_and_removes_copy`,
`real_cargo_stale_lock_populates_cache_without_changing_job_tree`,
`private_copy_preserves_symlinks_and_excludes_build_outputs`,
and `unsafe_lockfile_destinations_skip_unlocked_fetch_and_preserve_locked_error`
(`crates/motor-runner/src/isolation/cargo_fetch_tests.rs`);
`private_cargo_checkout_replaces_only_the_checkout_bind`
(`crates/motor-runner/src/sibling_snapshots/helper_tests.rs`). The real-Cargo
test uses a local file registry without network access and verifies that the
new version is cached while the job's lockfile bytes remain unchanged.
`cargo_stale_lock_advisory_precedes_job_stderr_without_shell_interpolation`
(`crates/motor-runner/src/isolation/javascript_tests.rs`) checks the exact
warning in both piped and file-backed job output.

On Linux, a failed locked JavaScript install in the workspace or a sibling
checkout warns on the job's stderr and the job still runs without the failed
install's dependencies. A failed install's partial dependency tree is removed,
so no later job reuses it, and a later job retries the install. Unsafe layouts,
missing tracked inputs and dependency
paths that escape the checkout still refuse the job before it starts.

A JavaScript project that has no usable lockfile is skipped with the same kind
of warning, and the job runs: a `package.json` at the root of a checkout
without `bun.lock`, `bun.lockb`, `package-lock.json` or `pnpm-lock.yaml` beside
it (for example a Yarn repository), and a lockfile without a `package.json`
beside it. Jobs on Windows do the same; they also skip a project whose only Bun
lockfile is the binary `bun.lockb`.

An install is reused only for the same inputs. These are the lockfile, the
manifests that take part, local dependencies, Bun's patch files, the settings
the package manager reads (such as `.npmrc`, `bunfig.toml` and
`pnpm-workspace.yaml`), and tracked files that those settings name. Tests:
`a_changed_bun_patch_gives_another_install_key` and
`files_that_steer_a_manager_are_in_its_install_key`
(`crates/motor-runner/src/isolation/javascript_inputs_tests.rs`).

Only the manifests that take part in an install are read: the project's own,
those of its workspace members, that of an enclosing workspace that lists the
project, and those of its local dependencies. A test fixture or template
elsewhere in the checkout can hold anything. If a manifest that takes part
can't be read, the install is skipped with a warning that names it. The same
happens if a manifest in a folder above the project can't be read, because it
could declare such a workspace.

A tracked link in the place of a workspace member, or of a folder on the way to
one, is not followed. If it leads to a folder of the checkout that holds
packages, the install is skipped with a warning that names the link. If it leads
out of the checkout, the job is refused.

Tests: `javascript_project_without_a_usable_lockfile_warns_and_the_job_runs`,
`javascript_install_ignores_manifests_that_take_no_part`,
`javascript_unreadable_participating_manifest_skips_the_install` and
`javascript_participating_manifest_symlink_still_refuses`
(`crates/motor-runner/src/isolation/javascript_tests.rs`);
`projects_without_a_usable_bun_lock_warn_and_the_rest_still_installs` and
`unreadable_project_manifest_skips_only_that_install`
(`crates/motor-runner/src/windows/bun/tests.rs`).

3.7. A caller root never changes what a job sees at `/Users`. Caller paths under
a configured prefix keep their own spelling, and paths outside it are served
exactly as before; see 3.8.

## 3.8 Caller-root mapping

A Linux caller keeps its checkout under `/home/<user>/...`, but no runner may
store it there: the build server's own `/home` holds the operator account, its
toolchains and the runner binary, and Boat's provider owns `/home` inside the
sandbox. A *caller root* therefore pairs one caller prefix with a host
directory the runner owns, `PREFIX=HOST` for short, for example
`--caller-root /home=/srv/build/callers/e2e/home`. The runner stores the
checkout under the host directory and binds it, read-write, at the caller's
`/home` path. Without fixed paths enabled, `pwd`, `$PWD`, git's
`safe.directory` entries, `WorkingDirectory` and compiler diagnostics use that
caller path. With fixed paths enabled, the caller alias remains available but
the job starts at the fixed path and streamed diagnostics are rewritten (3.9).

The guarantee is that the job cannot reach the host directory, not that it
cannot learn its name. A job can read its own mount table in
`/proc/self/mountinfo`. Its root field names the bound tree's source within the
backing filesystem, so it can reveal the host directory's path. The host
directory itself is not mounted into the job; only the job's checkout, target
and declared siblings from under it are exposed, at their caller paths. When a
refusal or error detail contains the configured host directory's spelling, the
runner replaces it with the caller prefix.

Jobs are the untrusted party. Host-side mutations of mapped trees (setup,
permission repair, reclaim, `forget-caller-root`) are safe against them: a job
runs only after setup, and the root-owned directories leading to its mount points
keep it from replacing any host directory above the mapped trees. Accounts with
write access to the host directory's parents are trusted operators. These
mutations don't defend against them.

This section states the contract a caller root hands the job. The operator side
(directories, unit flags, rollout and rollback) is in
[runner-install.md](runner-install.md#9-optional-caller-roots-for-home-checkouts).
Source: `crates/motor-runner/src/caller_path.rs` and
`crates/motor-runner/src/caller_path/` (`startup.rs`, `owner.rs`, `trash.rs`,
`forget.rs`).

3.8.1. **One host directory per instance.** The `e2e` instance uses
`/srv/build/callers/e2e/home`; Boat uses
`/var/lib/motor-boat/state/callers/home`. No two instances share one, so the
instance's own `daemon.lock` fences every mutation under it. The directory is
never the caller's real `/home`, never inside the state directory, and never
inside an owned workspace root. Test:
`caller_root_spelling_and_option_refusals_name_both_paths`
(`crates/motor-runner/src/caller_path/startup_tests.rs`).

3.8.2. **Owner marker.** Every start, and every `forget-caller-root`, reads
`HOST/.motor-owner` by a no-follow walk from `/`; a symlinked component or
marker refuses before anything outside the directory is opened. The marker names
the instance and the state directory that own the tree. A start refuses, naming
the path and both values, when the marker names another instance or state
directory, is unreadable or malformed, or is absent while the directory holds
entries. An empty directory is claimed by writing the full marker to an unnamed
file and publishing it with `linkat`, so exactly one of two concurrent first
starts wins and a crash before the link leaves the directory empty. The first
start with any caller root also writes `<state-dir>/caller-roots-ever-enabled`;
nothing removes it. Tests: `marker_claim_is_durable_and_names_instance_and_state`,
`absent_nonempty_malformed_and_nonregular_markers_refuse_without_state`,
`symlink_marker_and_ancestor_never_open_outside_fifo`,
`concurrent_first_claims_have_exactly_one_winner`,
`marker_crashes_before_link_leave_no_entry_and_after_link_can_resume`
(`crates/motor-runner/src/caller_path/owner.rs`).

3.8.3. **Mappings are fixed once enabled.** At start the runner reads every
mapping named by the catalog files and by every job record. A prefix missing
from the current `--caller-root` set, or configured with a different host
directory, refuses the start, naming the prefix and both remedies: restore the
flag, or run `forget-caller-root`. Nothing is reclassified, parked or deleted
automatically, and a refused start changes no catalog file, record or tree. A
restart with the same mapping, including a Boat stop and resume, replays against
the recorded host directory. Tests:
`sole_dual_key_pin_refuses_before_cleanup_in_both_move_directions`,
`same_mapping_restart_preserves_catalog_and_retained_job_pins`
(`crates/motor-runner/src/tests/caller_persistence.rs`).

3.8.4. **Spelling and reserved names.** A mapped path must be spelled
canonically: absolute, no `.` or `..` component, no repeated separator and no
trailing slash, so each stored tree has exactly one accepted spelling. A caller
path equal to the prefix (`/home` itself) is refused for every field, as is any
path with a component directly beneath the prefix whose name begins with
`.motor-`: the host directory's trash (`HOST/.motor-trash-<instance>`) and its
owner marker.

3.8.5. **Nested workspaces are refused under `/home` exactly as under
`/Users`.** A workspace, repository or sibling that lies inside, or contains, a
catalogued workspace, a sibling, a live job, a running admission or a running
prepare is refused with the same `workspace_setup_failed` detail, in both
orders, whether a job or a setup holds the first one. The detail names both
caller paths before anything is created. `/home/u/proj2` is accepted beside
`/home/u/proj`. Test:
`mapped_nested_workspaces_fence_catalog_running_starting_admission_and_prepare_in_both_orders`
(`crates/motor-runner/src/tests/caller_authorization.rs`); the `/Users`
equivalents are `nested_workspace_is_refused_before_any_workspace_is_created`
(`crates/motor-runner/src/tests/nested_workspaces.rs`).

3.8.6. **Trash.** Each host directory keeps one runner-private trash,
`HOST/.motor-trash-<instance>`, created `0700` and checked runner-private. Every
deletion of a mapped tree (drop, expiry, pressure eviction, retirement,
`forget-caller-root`) renames into that trash first and removes the record
second; a renamed tree is purged at once, and leftovers are purged at the next
start. Nothing lands in the state directory's `trash`. Tests:
`mapped_drop_renames_into_h_trash_even_on_states_mount_then_purges`,
`mapped_expiry_and_pressure_use_host_paths_and_private_trash`,
`only_caller_root_flag_drops_expires_and_pressure_evicts`,
`mapped_trash_requires_runner_private_mode_and_never_falls_back`
(`crates/motor-runner/src/tests/caller_trash.rs`).

3.8.7. **Returned files.** Returned files are read from the stored checkout and
reported, like every other caller-visible path, in caller spelling: a refusal
detail, a `workspace_changes` entry and a return manifest path name
`/home/...`, never the host directory. A link into the workspace is followed; a
link whose target leaves the caller workspace, including any target spelled with
the host directory, is `escape`. Tests:
`mapped_run_executes_in_the_host_checkout_and_returns_files_at_caller_paths`,
`mapped_chunked_returns_refuse_outside_and_host_form_links`,
`mapped_return_reads_use_host_files_and_refuse_escapes`
(`crates/motor-runner/src/tests/caller_authorization.rs`).

Returned files from Linux and macOS keep their executable bit. On macOS, files
returned from the build folder (`target/`) don't report the bit yet and are
left as before. When the bit is reported, paths with a `.git` component
(`.git` in any letter case) stay non-executable. See
[Direct runs](module.md#direct-runs) for local write modes.

3.8.8. **`forget-caller-root`** is the only way to retire a mapping. It takes
the instance's full serve argument list and the prefix:

```sh
motor-runner forget-caller-root --prefix /home --instance e2e --state-root <state-root> \
  --caller-root /home=/srv/build/callers/e2e/home # ... the instance's other serve options
```

The list is parsed exactly as `serve` and `check-options` parse it, so the
instance, state root, Boat profile and owned roots match the serving process,
and an instance's configuration is copied from its unit rather than retyped. A
`--caller-root` entry for the forgotten prefix must name the recorded host
directory: with a different one, forget refuses and names both values. Entries
for other prefixes are parsed and ignored.

- **Locks.** It takes `<state-dir>/daemon.lock` without waiting, so it requires a
  stopped runner and fails while the lock is held. It reads the owner markers of
  the forgotten host directory and of every other host directory a pinning
  record names, by the same no-follow read.
- **Live-unit fence.** It refuses before any mutation while a live
  `motor-job-*` unit belongs to this instance's jobs: the unit each job record
  names, plus the unit named by every job ID under `<state-dir>/jobs`. Linux job
  unit names carry no instance, so units of other instances share the same
  `systemctl` listing but never block this instance's forget; the operator still
  drains another instance before forgetting its prefix. Test:
  `forget_refuses_while_a_live_job_unit_exists_with_the_same_list_units_query`,
  `forget_proceeds_with_only_unrelated_live_units`,
  `forget_fence_with_a_live_unit_changes_neither_tree_nor_record`
  (`crates/motor-runner/src/tests/caller_forget.rs`).
- **Steps.** Each tolerates work already done, so a kill at any point leaves a
  runner that still refuses to start and a rerun that converges: every child of
  the host directory except its trash and marker is renamed into the trash; every
  tree outside it owned by a pinning `caller-catalog.json` entry alone (a
  workspace or a legacy checkout) goes through the
  normal deletion path into the trash of the host directory that holds it; the
  trashes are purged synchronously; and only then are the pinning
  `caller-catalog.json` entries and job records removed, after clearing
  `sibling_freshness` on the `catalog.json` record of a key found in both files.
  No `catalog.json` record is removed. The host directory, its empty trash and
  its marker remain, and the next start without the flag succeeds. Tests:
  `forget_sweeps_home_keeps_dual_keys_and_leaves_data_byte_identical`,
  `forget_with_flagged_serve_args_reaches_the_same_end_state`,
  `forget_with_mismatched_flagged_host_refuses_naming_both_and_changes_nothing`,
  `forget_rerun_converges_after_kills_in_steps_one_to_three`,
  `forget_rerun_converges_after_freshness_write_with_pins_remaining`,
  `forget_refuses_a_swapped_trash_and_leaves_the_sentinel`.

3.8.9. **Rollout.** Caller roots arrive in two steps: first a runner binary that
understands `--caller-root` but serves no caller root, then the units that carry
the flag. No binary that predates mapping may run against mapped state. The
operator procedure is in
[runner-install.md](runner-install.md#9-optional-caller-roots-for-home-checkouts).

## 3.9 Fixed checkout paths

3.9.1. **Opt-in, Linux only.** Fixed paths are off by default. The runner takes
repeated `--fixed-path-repository <root>` options, matching the request's caller
repository root exactly, or `--fixed-path-repository '*'` alone for every
repository. Roots must be absolute, distinct and contain no whitespace; `*`
cannot be mixed with roots. Enabling any repository requires isolation and a
valid `--account-subject <sub>` (`acct:` or `org:` followed by 26 Crockford
base-32 characters). Only a Boat runner may leave the subject out: its image is
the same for every account, so each job's verified lease names the account
(3.9.9). Without the opt-in, neither subject nor isolation is
required by these options. Windows and macOS runners are unchanged. Tests:
`accepts_fixed_path_roots_and_wildcard_without_tenant_mode`,
`refuses_malformed_fixed_path_roots`,
`fixed_paths_require_subject_and_isolation_only_when_enabled`
(`crates/motor-runner/src/main.rs`).

A Linux job VM gets its fixed path policy from the root-owned helper
[`job_vms.fixed_path_repositories`](hosted-host.md#helper-job-vm-settings)
map. The job cannot supply that policy.

3.9.2. **One path string, private checkouts.** An enabled job starts at
`/w/<account>/<repo-key>/<name>` plus its requested relative working directory.
`<account>` is the subject with `:` replaced by `-`; `<repo-key>` is the
repository's mirror key; `<name>` is the basename of the repository root, not
the worktree folder. Worktrees of one repository get the same string, but each
job's mount namespace binds only its own snapshot there. The caller's absolute
workspace path remains an alias of the same checkout. A job uses
`MOTOR_CALLER_WORKSPACE` to find that caller path; Git reads work through both
aliases. Tests: `fixed_paths_use_repository_identity_not_worktree_or_cwd`
(`crates/motor-runner/src/caller_path.rs`),
`isolated_fixed_paths_share_pwd_but_not_concurrent_checkouts`
(`crates/motor-runner/src/tests/isolated_caller_roots.rs`).

3.9.3. **Protections apply to every alias.** Every checkout overlay is repeated
at the same relative location under the fixed path with its original mode and
source. The read-only `.git` overlay and the
[source seal](#read-only-source) prevent writes to their protected files through
either alias; writes to `target/` and other job-writable files are visible
through both aliases. Each declared
sibling snapshot remains read-only at its canonical path, its alias next to the
caller workspace, and `/w/<account>/<repo-key>/<sibling-basename>`. Git's
`safe.directory` covers both checkouts and all sibling paths. Tests:
`repeats_every_checkout_overlay_with_its_original_mode_and_source`,
`fixed_siblings_use_snapshots_at_all_three_safe_directories`
(`crates/motor-runner/src/isolation.rs`),
`isolated_fixed_paths_preserve_read_only_and_writable_overlays`
(`crates/motor-runner/src/tests/isolated_caller_roots.rs`).

3.9.4. **Collisions use caller paths.** A sibling with the repository's basename,
or two siblings with one basename, makes that job use the legacy mounts, unit
arguments and build-directory preparation roots, with one warning and no rewrite.
Tests: `fixed_paths_reject_basename_collisions_and_keep_sibling_order`
(`crates/motor-runner/src/caller_path.rs`),
`rewrite_launch_map_pairs_checkout_and_siblings_and_omits_fallback`
(`crates/motor-runner/src/tests/monitoring.rs`),
`disabled_and_colliding_jobs_use_only_legacy_prepare_roots`
(`crates/motor-runner/src/cargo_build_dir.rs`). Disabled unit arguments are
checked by `job_unit_commands_match_the_pinned_argv`
(`crates/motor-runner/src/isolation/command_golden_tests.rs`); the collision
warning and complete fallback unit arguments have no dedicated test.

3.9.5. **Only streamed output is rewritten.** Before persistence and paging,
stdout and stderr replace the fixed checkout path with the caller workspace
path, and fixed sibling paths with their canonical caller paths. The saved map
also governs replay after reattach or restart. Files the job writes, including
logs and test reports, are not rewritten. Returned files and `workspace_changes`
are not rewritten either: they can contain the fixed path. Tests:
`rewrite_pipe_eof_and_reattach_preserve_bytes_sequences_and_map`
(`crates/motor-runner/src/tests/monitoring.rs`),
`isolated_fixed_paths_share_pwd_but_not_concurrent_checkouts`
(`crates/motor-runner/src/tests/isolated_caller_roots.rs`, compares an artifact
with streamed output). Returned-file and `workspace_changes` non-rewriting are
not covered by a dedicated test.

3.9.6. **Streaming boundaries preserve bytes.** The longest match wins, even
across reads or a 1 MiB page boundary. A match must end at EOF or be followed by
`/`, `:`, whitespace (space, tab, CR or LF), one of `"` `'` `` ` `` `)` `]` `}`
`>` `,` `;`, or ESC. Other bytes, including `+`, `@`, `~` and non-ASCII bytes,
continue a path and prevent replacement. Inserted bytes are not rescanned;
unmatched bytes stay byte-identical. A complete path at EOF is rewritten, but a
partial suffix is emitted unchanged, once, before the terminal record. Tests:
`longest_match_across_every_write_split_and_page_boundary`,
`only_listed_boundary_bytes_or_eof_allow_rewriting`,
`eof_resolves_complete_and_partial_paths_without_rescanning_insertions`
(`crates/motor-protocol/src/output_rewrite.rs`),
`rewrite_durable_two_monitor_restarts_preserve_source_offsets`,
`rewrite_durable_partial_path_survives_quiet_passes_and_exit_once`
(`crates/motor-runner/src/tests/monitoring.rs`).

3.9.7. **New worktrees may reuse checkout disks.** In Linux hosted execution,
a new worktree forks an eligible warm
checkout disk in the same account and repository when forking is enabled. It
starts empty if forking is disabled or no donor can be copied. Existing
worktrees keep their own disks.

3.9.9. **On a Boat machine the next folder takes over the checkout.** Boat
enables fixed paths for every repository, and the account in the path is the
subject of the job's verified lease. It is saved with the job. A job whose lease
names no valid account runs at the caller's paths. Admission renames the
machine's checkout of the repository to the arriving job's folder when all of
these hold; otherwise the checkout stays where it is and the job starts as usual:

- the job's folder has no checkout, and the machine holds exactly one of the same
  repository root;
- that checkout's last prepared job used the same fixed path, and so the same
  account;
- neither side declares siblings;
- no job is unfinished or being prepared, the runner is not draining, no job is
  quarantined and no source seal is pending. Admission waits up to 30 seconds for
  an earlier job's cleanup;
- the request passes ordinary path authorization, both folders are below the same
  workspace root or caller root, and the runner is root.

Only the name changes: files keep their inodes and times, and the ordinary reset
of a reused checkout follows. Records, output and returned files of the older
folder's jobs are stored by job ID and stay readable. The machine belongs to one
account, so no build result reaches another account. Tests
(`crates/motor-runner/src/tests/boat_checkout.rs`):
`the_next_folder_compiles_only_what_changed`,
`an_older_folders_job_stays_readable_after_a_restart_and_the_move`,
`every_unmet_condition_leaves_the_checkout_where_it_is`,
`a_job_of_another_or_no_account_never_takes_a_checkout_over`,
`only_a_boat_jobs_lease_names_the_account_of_its_fixed_path`,
`checkouts_move_within_a_mapped_root_and_never_between_roots`,
`startup_removes_interrupted_moves_below_every_checkout_root`,
`admission_waits_for_an_earlier_jobs_cleanup_but_not_for_ever`,
`admission_moves_the_checkout_only_as_root`. These tests run without a sandbox
and call the move behind the root check; the move and the fixed path inside a
Boat sandbox have no automated test.

## 4. Processes

4.1. A job has a private PID namespace and cannot see or signal processes
outside it. systemd >=257 uses `PrivatePIDs=yes`; the explicit Boat profile on
older systemd uses the runner's `job-pid-init` bootstrap, then execs the same
bash wrapper as PID 1 with the job beneath it. The bootstrap temporarily starts
as root, mounts namespace-local proc while retaining systemd's protected proc
submounts, and drops to `motor-job` with no capabilities, no-new-privileges,
a fresh user-owned session keyring and namespace seccomp before job code runs.
The trusted supervisor remains outside the namespace in the same cgroup. Tests:
`isolated_job_cannot_see_another_accounts_process`,
`boat_pid_init_unit_changes_only_what_the_init_needs`,
`namespace_filter_refuses_new_pid_namespaces_and_clone3_on_every_path`.
The live Boat probe checks PID 1, `/proc/1/cgroup`, outside-PID ESRCH, credentials,
capabilities, keyring ownership, proc protections and setsid-child cleanup;
portable tests do not establish those privileged transitions.

4.1.1. What a job sees in `/proc`: its own processes only
(`ProtectProc=invisible` hides other accounts'), plus the machine-wide entries
such as `/proc/stat`, `/proc/meminfo`, `/proc/cpuinfo`, `/proc/loadavg` and
`/proc/uptime`. `ps`, test harnesses and system-information libraries read
those (`ps` needs the boot time in `/proc/stat`). `ProtectKernelTunables=yes`
keeps `/proc/sys` and the other kernel-setting files read-only. Boat jobs see
exactly the same: the Boat profile does not set `ProcSubset=pid`, which would
hide every non-process entry and make `ps` fail. On Boat those entries describe
only the sandbox VM, which admits one job; on the build server they describe the
shared host, as they always have. Test:
`boat_command_preserves_isolation_and_limits_without_private_pids`
(`crates/motor-runner/src/isolation/tests.rs`); the live Boat probe checks the
mount and the entries from inside a job (`script/boat-image/README.md`).

4.2. The command starts only after the runner has written the job's durable
record: the service waits on a one-byte gate on its stdin, and end-of-file runs
nothing. After the gate the command's stdin is `/dev/null`. Tests:
`isolated_gate_eof_executes_nothing`, `isolated_job_stdin_is_eof_after_durable_gate`.

4.3. Cancellation and timeout kill the whole cgroup, including children that
ignore `SIGTERM`. Test: `isolated_cancel_kills_entire_cgroup_including_term_ignoring_child`.

4.4. A job starts with no ignored or blocked signals. Test:
`isolated_job_starts_with_no_ignored_or_blocked_signals`.

4.4.1. On Boat's older-systemd bootstrap path, the wrapper's exit file remains
authoritative and the supervisor mirrors its exit or terminating signal for
systemd's status fallback. Status 226 is a retry-safe refusal only with a
complete failure line in the root-only setup file, no wrapper exit code and
no job output. With neither a valid exit file nor that evidence, execution is
unknown; a wrapper-recorded exit 226 remains an ordinary job exit. Tests:
`supervisor_reproduces_real_exit_and_sigkill_wait_status`,
`boat_pid_namespace_setup_failure_is_refused_before_start_not_reported_as_exit`.

The exit inode is opened no-follow and parsed with a 33-byte read (32 bytes
maximum plus one overflow byte). That observation is carried into classification,
never reread, including for oversized or sparse files. Supervisor wait failure
uses status 227 and no retry-safe record; without a wrapper exit status the
outcome remains unknown. The supervisor never duplicates a child's core dump;
it mirrors the terminating signal with its own core-dumped bit clear.
The fallback also starts its own session, re-arms parent-death SIGKILL after
the credential drop, checks the supervisor pidfd to close the PPid-zero race,
and validates moved proc protections against a live independent reference.
Tests: `post_credential_drop_rearms_parent_death_signal`,
`job_group_sigcont_does_not_reach_supervisor_session`,
`supervisor_wait_failure_cannot_write_a_setup_record`,
`proc_protections_must_equal_the_independent_reference_after_moves`.

4.4.2. How a job can tell it is inside a motor job sandbox. On every Linux
host backend that runs jobs (the operator test instance, a Boat sandbox and a
hosted job VM) these hold, and callers may rely on them:

1. The job's process runs in the cgroup of its own transient system service,
   `/proc/self/cgroup` reads `0::/motor.slice/motor-jobs.slice/motor-job-<uuid>.service`, with a
   UUID in lowercase hyphenated form. It is the id of the runner that started the
   unit and need not equal the job id the caller sees: a hosted job runs under
   the guest runner's own id. The name comes from one function, `host_unit_name`
   in `crates/motor-runner/src/backend.rs`.
2. That cgroup is not delegated to the job: its directory and control files are
   owned by root, so the job cannot change its own limits. The one exception is
   `memory.pressure`, which systemd gives to the job account (mode 0644) so a
   process can watch its own memory pressure; it changes no limit. Some hosts'
   systemd leaves it owned by root instead (Boat sandboxes have been seen to), which
   is also valid: either way the cgroup mount is read-only, so the job cannot write
   it. Both parent slices, `motor.slice` and `motor-jobs.slice`, are owned by root.
3. PID 1 in the job's PID namespace (4.1) is the bash wrapper, running as the job
   account.
4. The job account is `motor-job` (2.1). The tenant image recipe pins it to the
   build server's uid and gid (999 and 986). Boat lets the system choose a free
   system uid and a dedicated primary group when building each image, and records
   the actual identity in the image inventory. Callers should check the sandbox
   properties above, not a particular account number.

A caller that checks these should check the full shape (slice, prefix, UUID
and suffix), not a prefix, and refuse when any of them differs. The root-only
operator test `isolated_job_vm_preserves_full_sandbox_contract`
(`crates/motor-host/tests/it/job_contract.rs`) checks every rule in 4.4.2 inside
a real job VM: the full cgroup path, root-owned slices and control files, the
read-only cgroup mount with the `memory.pressure` exception, PID 1's bash wrapper
and the `motor-job` account. It requires a dedicated root/KVM host and is not
portable qualification. The live Boat probe also checks PID 1 and
`/proc/1/cgroup` (4.1).

4.4.3. Linux job services and snapshot dependency helpers share
`motor-jobs.slice`. The guest slice bounds aggregate use and disables swap.
The host also applies [its own capacity limit](hosted-host.md#host-capacity).
The per-job limits in section 7.2 also apply.

Work services have `OOMScoreAdjust=900` and `OOMPolicy=kill`, so an OOM victim's
remaining processes are stopped. Runners stay outside that slice at `-900`.
Their `OOMPolicy=continue` keeps a killed launcher or permission-helper child
from making systemd stop the control-plane service as well.
The unprivileged build-server user manager cannot lower an inherited OOM score:
`script/runner/install-units.sh` therefore installs a privileged
`user@<operator-uid>.service` drop-in as well as the user runner units and the
system slice. Drain every instance and reboot before using the new negative
user-service score; reloading alone does not change the running user manager.
Boat and Linux guest runners are system services, so PID 1 can set their score
directly. The separate root permission-repair CLI raises its own score to 900;
root runners' in-process permission walks are still part of the runner.

Launch refuses a missing/unbounded slice rather than silently using systemd's
implicit unlimited slice. A killed launcher before gate release is setup
refusal, not an executed/lost job. A victim of an ancestor OOM still increments
its own `oom_kill` counter even if its own `max` and `oom` counters stay zero;
the OOM evidence remains available for inspection. A larger per-job limit does
not raise the shared host budget.

Tests: `installed_units_reserve_host_memory_and_protect_user_runners`,
`missing_or_unbounded_job_slice_refuses_execution`,
`dead_launcher_never_counts_as_a_started_job_even_if_unit_is_active`,
`ancestor_slice_oom_keeps_victim_counters_and_vcpu_advice`, and the operator-only
`isolated_job_memory_budget_and_oom_priority_protect_runner` (real cgroup limits,
job membership and `/proc` OOM scores; it does not exhaust host RAM).

4.5. The command runs as `bash -c <command>` with the request's working
directory. Its environment is the request's filtered variables (5.1) with the
runner's values forced for `HOME`, `CARGO_HOME`, `RUSTUP_HOME`, `PATH`,
`TMPDIR`, `TMP`, `TEMP`, `USER`, `LOGNAME`, and `SHELL`. For jobs without network
access, the runner also sets `CARGO_NET_OFFLINE=true`. Network jobs get no
`CARGO_NET_OFFLINE`, even if the caller's environment included it.
Tests: `systemd_job_command_preserves_shell_source_and_forces_private_tmp`
and `systemd_job_command_sets_cargo_defaults_for_network_access`.

4.5.1. **Exit codes of a pipeline.** Bash reports only the last part of
`test | tail`. When the command's text contains a `|`, the shell that runs it
therefore starts with a small file owned by the runner (`BASH_ENV`), which sets
an EXIT trap that writes the shell's `PIPESTATUS` to `/motor-output/pipestatus`.
The runner reports the codes as `pipestatus` in the terminal record; see
[wire-protocol.md](wire-protocol.md#4-outcomes) for when the field is absent.

- Only that shell gets `BASH_ENV`, and the file unsets it before the command
  runs. The unit shell around it, scripts the job starts and the job's
  environment don't have it, and callers can't send it (5.1).
- A command without a `|` starts exactly as described above. With an EXIT trap
  bash no longer replaces itself with a single command, so a crash by signal
  would be reported differently.
- The recorder is read-only for the job. The record is one of the fixed output
  files, allocated before the job starts, so it can be written on a full disk
  but not replaced. The runner reads it after the unit has ended, without
  following links, at most 513 bytes, and accepts only one line of 2 to 64
  numbers from 0 to 255. Everything else counts as no report. A job recovered
  after a runner restart is read the same way.
- The job can write any numbers there, just as it can print any output. The
  outcome, exit code, warnings, retries and billing never depend on the record.

Windows and macOS jobs use the same recorder through their guest agents; see
[windows-jobs.md](windows-jobs.md#3-what-a-windows-job-sees) (3.3) and
[macos-runner.md](macos-runner.md). Tests:
`recorded_pipelines_keep_output_and_exit_code_and_only_the_command_sees_the_recorder`,
`the_recorder_reaches_a_unit_through_its_shell_and_read_only_tools_alone`
(`crates/motor-runner/src/isolation/pipeline_tests.rs`),
`callers_cannot_send_the_names_that_control_pipeline_recording`
(`crates/motor-protocol/src/environment.rs`) and the operator-only
`isolated_pipeline_exit_codes_reach_the_terminal_record`
(`crates/motor-runner/src/tests/pipestatus.rs`).

## 5. Environment from the caller

5.1. Only build variables cross from the caller: names starting with `RUST_`,
`CARGO_` or `NEXTEST_`, plus `RUSTFLAGS`, `RUSTDOCFLAGS`, `RUSTUP_TOOLCHAIN`,
`CI`, `NO_COLOR`, `CLICOLOR` and `CLICOLOR_FORCE`. `RUSTUP_TOOLCHAIN` selects an
installed Rust toolchain. The toolchains are part of the read-only job image
(listed in `script/runner/toolchain.json`), so a `rust-toolchain.toml` naming one
that isn't installed fails when rustup tries to install it; select an installed
one with `cargo +<version>` instead. No other `RUSTUP_*` name is admitted, including
`RUSTUP_HOME` and `RUSTUP_DIST_SERVER`. `CARGO_HOME`, `CARGO_INSTALL_ROOT`,
`CARGO_TARGET_DIR` and `CARGO_BUILD_*` other than `CARGO_BUILD_JOBS` are
dropped, as is any name containing `TOKEN`, `SECRET`, `PASSWORD`, `KEY` or
`CREDENTIAL`. The client and the runner apply the same predicate
(`motor_protocol::allowed_env`). Names the runner reserves for itself, such as
`BASH_ENV`, `CK_REMOTE_SOURCE_CLEAN` and `MOTOR_PIPESTATUS`, are dropped too. Tests:
`callers_cannot_send_the_names_that_control_pipeline_recording`,
`client_and_runner_share_one_environment_predicate`,
`transport_spy_filters_names_and_values_before_serialization`
(`crates/motor-module/tests/it/safety.rs`).

Isolated Linux Rust jobs default to
`CARGO_PROFILE_DEV_DEBUG=line-tables-only` and
`CARGO_PROFILE_TEST_DEBUG=line-tables-only`. Line-only debug info keeps file and
line numbers in panics and backtraces, but omits debugger variable and type
detail. A job wanting full debug info for a debugger or a tool that reads
variables can set `CARGO_PROFILE_DEV_DEBUG=true` (or set `debug` in its
repository's profile). macOS and Windows jobs are unchanged. Tests:
`linux_debug_defaults_keep_line_tables`,
`isolated_jobs_preserve_submitted_profile_debug`.

Neither default is injected if the submitted environment already contains
either variable, with any value, or if the checkout's root `Cargo.toml`,
`.cargo/config.toml` or legacy `.cargo/config` sets `profile.dev.debug` or
`profile.test.debug`. Package-level overrides do not opt out; they still apply
on top of the default. A file that fails to parse logs a warning and counts as
unset. Tests: `either_submitted_debug_variable_suppresses_both_defaults`,
`root_manifest_profile_debug_suppresses_both_defaults`,
`cargo_config_toml_profile_debug_suppresses_both_defaults`,
`legacy_cargo_config_profile_debug_suppresses_both_defaults`,
`package_debug_overrides_do_not_suppress_profile_defaults`,
`unparsable_cargo_files_keep_debug_defaults`.

Only regular files of at most 1 MiB from the job's snapshot tree are
inspected; symlinks and oversized files count as unset. Tests:
`symlinked_cargo_profiles_keep_defaults_without_following_targets`,
`symlinked_cargo_directory_keeps_defaults_without_following_targets`,
`oversized_cargo_profiles_keep_defaults`.

Changing the default costs one rebuild of every warm workspace and new cache
entries, because Cargo's environment is part of the cache key.

Linux jobs on registered servers also find OpenJDK 21 and the Android SDK,
NDK and CMake, read-only, with `ANDROID_HOME`, `ANDROID_NDK_HOME` and
`JAVA_HOME` set by the runner; the overflow image (Boat) has neither the tools
nor the variables. Android builds should put `GRADLE_USER_HOME` and their build
folders below the checkout's `target/`, because everything else that Git
doesn't track is cleaned between jobs. See
[runner-install.md](runner-install.md#android-builds-in-linux-job-images).
Tests: `image_android_variables_match_the_toolchain_manifest`,
`images_without_the_android_sdk_get_none_of_its_variables`.

5.2. Explicit `ck motor run --env NAME=VALUE` flags are refused before submission
or upload if the name would not be forwarded; set the variable inside the
command instead. Agent callers through `exec.run` still have non-admitted names
dropped without refusing the job. The `accepted` stream record that confirms
job acceptance lists the names that ck-motor dropped, never their values. Tests:
`refused_explicit_env_fails_before_request_or_upload`
(`crates/motor-module/src/cli.rs`),
`accepted_reports_dropped_env_names_without_env_values`
(`crates/motor-module/tests/it/recovery.rs`).

## 6. Network

6.1. An offline job, one whose `run` frame has no `network`, has its own network
namespace with only a loopback interface (`PrivateNetwork=yes`). It can bind any
port, including low ports, on its own loopback, and reach nothing else. Tests:
`isolated_job_binds_low_ports_on_its_own_loopback_only`,
`isolated_net_offline_job_control`.
Linux job toolchain qualification also binds and connects `::1` in the job's
namespace, exchanges TCP data, and fails if IPv6 loopback is unavailable.
Its runtime report records the failing operation and errno, kernel command line,
IPv6 proc-file presence and namespace IPv6-disable settings. Tests:
`test_ipv6_loopback_probe_binds_and_connects`,
`test_every_linux_job_requires_ipv6_loopback`
(`script/runner/test_toolchain_parity.py`).

6.2. The runner gives a job outbound access only if the `run` frame carries
`network: "outbound"`. `ck-motor` decides what it sends. With its
`network_routing` setting on, it sends the request for each Linux job whose
caller asked for outbound access, and with `linux_jobs_online_by_default` also
on, for Linux jobs whose caller made no request. Both settings are on by
default, so a job without an explicit request is usually not an offline job.
With `network_routing` off, `ck-motor` refuses explicit requests and sends every
other job without `network`. See
[Linux network access](module.md#linux-network-access).

The runner grants a request only when started with `--job-network veth` and, at
startup, finds its `motor_net` firewall table, IPv4 forwarding and the `sudo`
rules it needs
(see [runner-install.md](runner-install.md#6-optional-job-networking)). Any missing piece refuses the job
before upload with
`network_unsupported`, whether the caller or the default made the request. The
runner never silently downgrades or upgrades what the frame asks for. Tests:
`network_admission_refuses_before_upload_with_missing_prerequisite`,
`network_hook_grants_only_opted_in_runs_and_reaches_terminal`
(`crates/motor-runner/src/tests/network.rs`),
`network_routing_off_refuses_before_contacting_runner`,
`network_routing_missing_grant_cancels_before_upload_and_refuses_once`
(`crates/motor-module/tests/it/recovery.rs`).

6.3. A job granted outbound access gets a veth pair into its namespace (its
side is `eth0`, IPv4 only) and reaches the internet through NAT. The runner
turns IPv6 off on `eth0`; on a kernel with no IPv6 at all (and hence no
`/proc/sys/net/ipv6`) there is nothing to turn off and the step is skipped.
Such a kernel cannot pass the job IPv6-loopback qualification. Any other failure of that
step, including a failed write while IPv6 exists, fails the attach. Test:
`eth0_ipv6_disable_is_skipped_only_when_the_namespace_has_no_ipv6`
(`crates/motor-runner/src/network_linux.rs`). The runner
checks at startup that the `motor_net` nftables table is present; the operator
installs it (see [runner-install.md](runner-install.md#6-optional-job-networking)). The table
(`script/runner/motor-net.nft`) lets the job open connections only to public
IPv4 addresses: private, loopback, link-local, carrier-grade NAT,
documentation, multicast and reserved ranges are rejected, as are connections
to the host and its gateway. Inbound connections to the job are dropped. Its
resolver is a fixed read-only `/etc/resolv.conf` naming public DNS servers.
Network jobs leave Cargo's offline setting to the project's Cargo configuration
(Cargo defaults to online). Tests (operator-only,
need the table installed; they sample blocked destinations rather than every
range): `isolated_net_public_https_dns_read_only_resolver`,
`isolated_net_input_rejects_host_and_gateway`,
`isolated_net_forbidden_destinations_fail_fast_tcp_and_udp`,
`isolated_net_private_namespace_low_ports_and_cargo_defaults`,
`isolated_net_forward_drops_inbound_and_unrelated`.

6.4. Windows and macOS jobs never get outbound access, whatever the settings say.
For Windows, see [windows-jobs.md](windows-jobs.md).

## 7. Limits

7.1. A job's vCPU claim is its allowed CPU set (`AllowedCPUs=`), so it cannot
run on more CPUs than it reserved. See [scheduling.md](scheduling.md) for how
CPUs are chosen. Test: `systemd_job_command_enforces_recorded_cpu_set_and_memory`.

7.2. In a hosted server VM, `MemoryMax=` is the host-verified lease's `mem_mib`
plus `mem_burst_mib` if present, not a caller-controlled request field.
Without host memory metadata, the runner
keeps the 3.5 GiB per vCPU rule with a 16 GiB floor. The ordinary Linux runner
also keeps that rule; Boat, Windows and macOS limits are unchanged.

The cap covers the job's whole memory cgroup, including its private `/dev/shm`
tmpfs, whose size cap equals `MemoryMax`. Reclaimable file cache is reclaimed
before a process is killed, so size jobs by the working set: heap, shared memory
and kernel memory. Results report the highest sample as `memory_peak_working_mib`
and the reservation (`mem_mib`, without burst) as `memory_stated_mib` when known.
The same rule applies when the host stops the VM. A job killed at its own limit
reports `oom_kill` with `cause: job_limit`, so the caller can state a larger size.
The aggregate limit of `motor-jobs.slice`, which holds every job on the
machine, still applies. For jobs whose lease allows
burst memory, `mem_over_mib_ms` is the memory the job used above its stated size,
summed over time in MiB-milliseconds. When a job ends and its cgroup is removed,
the figure covers the job up to its last memory reading; a read that fails while
the job is still running makes the figure unknown instead. Tests:
`systemd_job_command_enforces_recorded_cpu_set_and_memory`,
`memory_max_scales_per_vcpu_with_a_sixteen_gib_floor`,
`tenant_unit_uses_host_memory_and_keeps_other_target_limits`,
`burst_job_record_preserves_attribution_and_job_local_limits_on_reopen`,
`pressure_terminal_uses_latest_sample_and_unobserved_results_are_null`,
`receipt_is_the_only_oom_evidence_and_never_corrects_an_earlier_usage`,
`overage_ends_at_last_observation_when_cgroup_is_gone`,
`overage_ignores_cgroup_absence_before_first_observation`,
`overage_distinguishes_unmeasured_zero_gaps_and_saturates_safe_integers`,
`sampler_publishes_overage_when_cgroup_disappears_before_stop`, and operator-only
`isolated_tenant_stated_memory_kills_above_limit_and_allows_below`.

7.3. The request's `timeout`, in seconds, runs from the moment the job starts,
not from acceptance. When it expires the runner kills the cgroup and the
terminal record carries `killed: deadline`. The runner checks deadlines on its
25 ms scheduler tick, independently of the background maintenance worker, so
retention cleanup does not suspend deadline enforcement or dispatch. Tests:
`engine::tests::state_lock::deadline_kill_proceeds_while_scheduled_maintenance_is_blocked`
and
`engine::tests::cancellation_deadline_and_drop_kill_even_term_ignoring_groups`
(operator-only).

7.4. A job's disk use is not capped per job. The runner protects the host with a
free-space floor at admission; see [scheduling.md](scheduling.md#disk-admission).
A job can fill the disk while it runs. Not covered by a test.

7.5. There is no per-job limit on the number of processes or threads beyond
the memory cap and the host's own limits. Not covered by a test.

7.6. Linux jobs start with an open-file soft
limit of 65536 and hard limit of 524288 (`LimitNOFILE=65536:524288`). macOS jobs
start with a soft `RLIMIT_NOFILE` of `min(65536, hard)`, leaving the inherited
hard limit unchanged. Windows jobs have no POSIX open-file limit. Tests:
`job_units_raise_nofile_soft_limit_and_keep_the_hard_limit`,
`isolated_job_starts_with_65536_nofile_soft_limit_and_524288_hard_limit`
(operator-only), and
`execution::tests::job_nofile_soft_limit_is_capped_by_the_inherited_hard_limit`
(`crates/motor-macagent/src/lib.rs`).

## 8. What isolation does not provide

- It is a filesystem, credential and network boundary inside one shared Linux
  kernel, not a virtual machine. A kernel vulnerability reachable from an
  unprivileged process crosses it.
- Jobs from the same caller share the `motor-job` account. Separate sandboxes,
  a private PID namespace and per-job directories keep them apart, but they are
  not separate users.
- A job granted outbound access can send any file it can read to the internet,
  including its workspace. `ck-motor`'s default settings request this access for
  every Linux job.
