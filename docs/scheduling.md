# Scheduling, capacity and disk admission

This document describes how the runner decides which job runs next, which CPUs
it gets, when a job is refused for capacity or disk, and how long it keeps job
history and workspaces. The code is in `crates/motor-runner/src/engine.rs`,
`cpu.rs` and `disk.rs`. [ARCHITECTURE.md](../ARCHITECTURE.md) shows where these
parts sit; [wire-protocol.md](wire-protocol.md) defines the refusals they
produce.

## vCPU claims

- A job claims exactly its `weight_hint` vCPUs, or 2 when the request has none.
  The command's own flags and environment (such as `-j` or `CARGO_BUILD_JOBS`)
  do not change the claim. Test: `claims_are_exact_and_unsized_jobs_always_claim_two`
  (`crates/motor-runner/src/tests/vcpu.rs`).
- The claim is also the default for `CARGO_BUILD_JOBS`, `RUST_TEST_THREADS` and
  `NEXTEST_TEST_THREADS`. A job on a Boat overflow machine is alone there, so it
  has no CPU quota and no `AllowedCPUs=`, and these defaults are all of the
  machine's cores; its claim and its usage record keep the vCPUs it asked for.
  Tests: `a_boat_job_defaults_to_every_core_of_its_machine`
  (`crates/motor-runner/src/backend_tests.rs`),
  `boat_command_preserves_isolation_and_limits_without_private_pids`
  (`crates/motor-runner/src/isolation/tests.rs`).
- A claim of 0, or larger than the runner's claim limit, is refused before
  upload with `runner_full` and a detail naming the limit. The claim limit is
  the smaller of `max_weight` and the allocatable CPU count, or just
  `max_weight` when Linux jobs are confined to a CPU list (below). Tests:
  `oversized_and_zero_claims_are_refused_before_start_with_limit_detail`,
  `oversized_vcpu_refusal_detail_reaches_the_run_terminal`
  (`crates/motor-module/tests/it/recovery.rs`),
  `linux_cpu_list_refuses_claims_above_max_weight_before_start_without_waiting`
  (`crates/motor-runner/src/tests/vcpu.rs`).
- A claim within the limit waits if running jobs and setups leave it too little
  room. `max_weight` is set at startup, so a claim above it cannot start and is
  refused even when no CPU list is configured. Tests:
  `pinned_job_waits_until_its_exact_claim_fits_max_weight`,
  `without_a_linux_cpu_list_claims_above_max_weight_are_refused_before_upload`.
- Every new Linux job requires a hosted lease. A broker `no_host_fits` response
  returns a typed refusal; it never sends the job to a direct build-server
  runner. Test: `linux_exec_refusals_and_followups_never_reach_a_direct_runner`.
- The background warm build claims up to 4 vCPUs, fewer on a smaller host.
  Test: `internal_warm_build_shrinks_to_a_small_host`.

## The CPU allocator

The runner gives each Linux job specific logical CPUs, records them in the job
record before setup, and pins the job's service to them with `AllowedCPUs=`
(except on a Boat overflow machine, where the job is alone).

- The topology comes from the host's online CPUs and their hyperthread siblings.
  For isolated Linux jobs, the runner intersects those CPUs with the effective
  CPU set of `motor-jobs.slice`, including inherited limits. For jobs launched
  directly by the Linux runner, it uses the runner's inherited CPU affinity.
  By default, if at least four physical cores remain, the first core and its
  siblings are kept for the runner and the system; smaller sets keep nothing
  back. Tests: `realized_job_slice_limits_placement_and_recomputes_daemon_reservation`,
  `topology_reads_online_siblings_and_reserves_cpu_zero_core`,
  `small_hosts_keep_every_cpu_allocatable`.
- Placement prefers whole free sibling pairs; an odd claim prefers a pair that
  is already split. Tests: `even_claims_use_whole_pairs_without_overlap_while_free`,
  `odd_claims_prefer_an_already_split_pair`,
  `fragmented_even_claim_uses_free_threads_before_overlap`.
- When no free CPUs are left, a claim overlaps the least-claimed CPUs. CPU sets
  are therefore exclusive only while the host has free CPUs. Test:
  `overlap_uses_least_claimed_cpus_only_after_free_cpus`.
- Recorded CPU sets of jobs still running are registered again after a runner
  restart. Test: `recorded_live_cpu_sets_reregister_after_restart`.
- The service's memory cap follows the claim; see
  [job-isolation.md](job-isolation.md#7-limits). Test (operator-only):
  `isolated_four_vcpus_enforce_cpu_set_and_memory_max`.

### Confining Linux jobs to a CPU list

`serve --linux-cpus <list>` (for example `12-15,28-31`) places Linux jobs only
on the listed CPUs, with no core held back for the daemon; a sibling outside the
list is never used. Startup refuses an explicitly configured CPU outside the
available CPU set rather than silently dropping it. Absent the option, the
topology above is unchanged. With the option:

- The claim limit is `--max-weight`, not the number of listed CPUs. A claim up
  to it is admitted and placed on at most as many CPUs as the list has,
  sharing them as overlapping claims already do; a larger claim is refused
  before start with `runner_full`, whose detail names the limit and the list,
  instead of waiting for capacity that can never come. Tests:
  `linux_cpu_list_confines_placement_and_admits_claims_up_to_max_weight`
  (`crates/motor-runner/src/cpu_tests.rs`),
  `linux_cpu_list_runs_a_long_twelve_vcpu_job_on_the_eight_listed_cpus`,
  `linux_cpu_list_refuses_claims_above_max_weight_before_start_without_waiting`,
  `linux_cpu_list_must_name_online_cpus` (`crates/motor-runner/src/tests/vcpu.rs`).
- Windows avoidance (`--windows-cpus` with `--windows-slot-lock`) still
  applies to the listed CPUs. When the Windows CPUs cover the whole list while
  the Windows slot is active, placement fails open with its rate-limited
  warning, so Linux jobs share the Windows threads and never wait for the slot.
  Tests: `confined_linux_cpus_share_windows_threads_while_the_slot_is_active`,
  `linux_cpu_list_shares_the_windows_threads_while_the_slot_is_active`.
- The option is refused on a VM instance, with an empty list, a CPU that is
  not available to jobs, or `--max-weight 0`.

### Memory and the jobs slice

Every Linux job unit runs in `motor-jobs.slice`. A unit's `MemoryMax` is the
claim's `memory_max` clamped to the slice's `MemoryMax`, so a job that
outgrows the slice ends as the slice's OOM kill, reported as before. Only
hosts with an operator-declared `jobs_min_bytes` in
`/etc/motor-host/capacity.json` promise the 16 GiB per-job floor. If that
minimum or the live slice's `MemoryMax` is below the floor, Linux jobs are
refused before start with `workspace_setup_failed` and a detail naming the
repair (raise `jobs_min_bytes` and re-run `provision.py apply-jobs-slice`);
this is a host setup fault, not a full runner. The declared minimum is
separate from the combined Linux and Windows slice maximum. Without a
declaration, Boat, tenant guests and other host-backend instances admit jobs with
limits clamped to the slice, even below 16 GiB. The runner reads both the
slice limit and the declaration at startup and at each maintenance pass (at
least once a minute), not on every admission.
Tests: `the_unit_limit_is_clamped_to_the_slice_and_never_above_it`,
`an_undeclared_boat_sized_slice_admits_eight_vcpus_and_clamps_the_unit_limit`,
`admission_refuses_before_start_when_the_declared_minimum_is_below_the_floor`,
`admission_accepts_when_the_declared_minimum_and_slice_cover_the_floor`,
`maintenance_picks_up_a_changed_ceiling_before_the_next_job_is_decided`,
`maintenance_picks_up_a_changed_declaration_without_changing_the_slice`
(`crates/motor-runner/src/tests/jobs_slice.rs`).

## Capacity

- `max_weight` (default 28; `serve --max-weight N`) bounds the sum of vCPU
  claims of running jobs and setups in progress. Each setup counts as soon as it
  is chosen. Test: `dispatch_indexes_add_each_starting_weight_and_cpu_claim_before_selecting_next`
  (`crates/motor-runner/src/tests/gate_priority.rs`).
- `max_queue_depth` (default 64; `serve --max-queue-depth N`) bounds jobs that
  are accepted but not yet running, including those still uploading. A request
  beyond it is refused with `runner_full` before any `accepted` record. Tests:
  `health_counts_admission_refusals_without_acceptance`,
  `queue_depth_counts_sixty_four_awaiting_bundles`
  (`crates/motor-module/tests/it/recovery.rs`).
- The Windows instance fixes every job's claim and `max_weight` at 4, so it runs
  one job at a time; see [windows-jobs.md](windows-jobs.md). Test:
  `windows_weights_are_fixed_and_warm_builds_and_caller_catalog_are_disabled`.

## Queue order

On Windows and macOS, a checkout runs one job at a time. Its oldest waiting job
is its head; the dispatcher chooses among heads:

1. Gate jobs (direct `ck motor run` jobs, marked only when both sides negotiated
   the `gate_jobs` capability), in arrival order. Test:
   `gate_gets_next_eight_permits_before_older_workers_and_later_gates`,
   `gate_mark_is_honored_only_after_capability_negotiation`.
2. Heads that have waited 60 seconds or more, oldest first.
3. Newer heads, rotating between workspaces by least recent dispatch.
4. Background warm builds and cache fills, last.

Jobs from push gates go ahead of ordinary jobs, but only of those that have
waited less than 10 minutes. An ordinary job that has waited 10 minutes takes
its turn by arrival among the gate jobs, so gate traffic can't hold it back
until its queue wait runs out.

Linux gate submissions take host-only leases unless explicitly opted in with
`ck motor run --allow-spill`. They carry the same `run.gate_job` mark through motor-host. The mark
does not affect broker placement. Each tenant VM has its own runner and queue,
so priority can reorder only that tenant's jobs, never another tenant's jobs.
Explicit repository routes still take precedence. Gates have a 4-hour
queue budget; `no_host_fits` returns a typed refusal rather than sending the job
to a direct runner.
Hosted Linux jobs from one checkout run on up to four server-side copies of the
checkout and wait for a checkout copy only when all four are busy. Waiting for
the broker to report that a busy checkout copy is free again does not spend the
job's queue-wait budget, whether the limit is explicit or the 4-hour default.
Tests: `fleet_gate_takes_a_host_only_lease_and_sends_the_gate_mark`,
`fleet_gate_allow_spill_keeps_gate_priority_and_respects_network_veto`,
`linux_exec_refusals_and_followups_never_reach_a_direct_runner`,
`relay_preserves_gate_capability_and_run_mark_for_the_tenant`,
`tenant_gated_run_gets_permits_before_an_older_queued_worker`.

When a head does not fit the free capacity, smaller heads behind it may run in
its place (backfill) for its first 60 seconds. After that, or when the blocked
head is a gate job, backfill stops until it fits. A head blocked by its own
workspace (a checkout in use, a deletion, a sibling conflict) does not stop
others. A head whose last start attempt failed (its setup record or the
catalog could not be saved, say) is queued again and not started before a
retry delay, 1 second doubling to at most 60 seconds per consecutive failure.
During that delay it keeps its place and its claim on capacity, exactly as a
head waiting for permits: a gate or aged head still stops backfill, and when
nothing else (a workspace owner, a sibling checkout) holds it, its
`waiting_on` is `permits`. A head whose earlier start attempt is still being
cleaned up (a Windows VM not yet confirmed stopped) waits like a head blocked
by its own workspace, with `waiting_on` = `workspace setup`, and stops no one:
that cleanup has no upper bound. Tests:
`a_gate_in_its_start_retry_delay_still_fences_capacity`,
`a_gate_with_cleanup_pending_fences_nothing`
(`crates/motor-runner/src/tests/gate_priority.rs`). Running jobs are never
stopped or moved to other CPUs, and no capacity
is permanently reserved. Tests: `capped_head_allows_backfill_only_until_its_grace_expires`
(`crates/motor-runner/src/tests.rs`), `capacity_blocked_gate_still_fences_smaller_workers`,
`workspace_conflicted_gate_does_not_block_independent_workers`,
`waiting_gate_does_not_stop_or_repin_running_workers`.

## Queue wait

- A hosted job waiting for capacity during placement uses its queue-wait
  budget. If the budget runs out with capacity as the final cause, `ck-motor`
  reports `refused_before_start` / `queue_wait_exceeded`, the same reason as
  for an expired wait in a machine's queue.
- While a macOS or Windows job waits at the broker, its wait text names the
  builds ahead of it and the end of a reservation that keeps every suitable
  server busy, when the broker reports them. Neither affects the queue-wait
  budget. Test:
  `native_waits_name_the_brokers_queue_until_an_answer_leaves_it_out`.
- A job's queue-wait clock starts when its bundles are verified and pinned, not
  at acceptance; upload, fetch and setup do not count. Test:
  `upload_fetch_and_setup_do_not_spend_queue_wait_budget`.
  A job that is queued behind a running owner of its workspace starts with its
  clock paused. A job queued again after a failed start resumes its clock at
  that moment, so the failed attempt's setup does not count either. Tests:
  `a_fetched_job_behind_its_workspace_owner_starts_paused`,
  `a_requeued_job_is_not_charged_for_its_failed_setup`
  (`crates/motor-runner/src/tests/state_lock.rs`).
- While the job is queued, its heartbeats carry `queue_wait_ms`. The clock
  advances for capacity and other shared scheduler blockers, but pauses while
  the only blocker is an earlier job that owns the same workspace, or a job in
  another workspace that checks this workspace's directory out as a sibling
  (`waiting_on` = `sibling user of this checkout`). It still advances if the
  job would not fit even once that holder frees its permits. If another
  blocker appears, queue time resumes from its accumulated value. Cancellation
  still removes a queued job; the request's execution timeout still starts when
  its command starts. Job status reports the current scheduler blocker in
  `waiting_on`.
  Before reserving capacity, the runner refuses a queued job that waited behind
  other work until it reached its queue-wait limit and moves on to the next
  job, so a job whose turn comes after its limit is never set up. A job that can
  start the first time it is considered starts, even with a zero limit and while
  unrelated jobs run.
  The client keeps a local deadline from `queue_wait_ms` and, when the budget
  runs out, asks the runner to withdraw the job. The runner answers `withdrawn`
  if the job ends refused for queue wait (`refused_before_start` /
  `queue_wait_exceeded`), whether this request, an earlier one or dispatch
  refused it, or `started` if withdrawal no longer applies. The job's terminal
  record still decides the outcome.
  If the refusal no longer has a live blocker to report, its detail shows the
  last observed holders and queue heads, with the time they were seen. Tests:
  `zero_queue_wait_withdraws_and_cancel_is_idempotent`
  (`crates/motor-module/tests/it/recovery.rs`),
  `only_observed_permit_wait_can_withdraw_not_elapsed_acceptance`,
  `workspace_owner_wait_does_not_spend_queue_wait_budget`,
  `queue_wait_clock_resumes_for_capacity_after_workspace_owner_finishes`,
  `sibling_user_wait_is_named_with_its_holder_and_does_not_spend_queue_wait_budget`,
  `sibling_user_wait_still_spends_budget_when_capacity_would_also_block`,
  `cancelled_workspace_waiter_is_removed_from_the_queue`,
  `jobs_waiting_on_a_workspace_keep_fifo_order`
  (`crates/motor-runner/src/tests.rs`),
  `streamed_elapsed_queue_time_sets_a_local_deadline`
  (`crates/motor-module/src/queue_tests.rs`).
- For per-job hosted execution, a claim that passes the host's memory check
  reserves stated memory plus boot overhead before VM boot; the reservation
  reduces admission and advertised free memory. A same-checkout disk waiter
  holds no memory reservation while waiting for its checkout. The host's
  pre-start deadline begins once the checkout disk is ready and includes the
  caller's queue-wait budget plus a cancellation grace period. Expiry before VM
  boot and Run delivery ends as `refused_before_start` / `queue_wait_exceeded`,
  with `ran: none` and zero usage.

  In per-job mode, a job waiting for its checkout disk starts only if there is
  enough time left in its billing window to boot the VM, run for the full job
  limit, and report usage. Otherwise the host refuses the job as never started
  (`queue_wait_exceeded`); resubmit it to try again.

  If a job’s checkout disk stays ready for at least one minute but the job still
  cannot boot for lack of memory, the host reserves that job’s memory and
  advertises correspondingly less free memory. The host makes at most one such
  reservation at a time, for the longest-waiting boot-ready job. The reservation
  ends when the job boots or ends, or if its disk is no longer ready; the usual
  queue-wait limit still applies. Tests:
  `boot_ready_waiter_holds_memory_after_one_minute_and_boots_when_memory_frees`,
  `only_the_longest_boot_ready_waiter_holds_memory`,
  `simultaneous_boot_ready_waiters_hold_memory_in_admission_order`,
  `losing_disk_readiness_releases_the_hold_and_restarts_the_timer`,
  `disk_waiter_that_fits_on_its_first_ready_attempt_boots_without_a_hold`,
  `claim_with_an_admission_reservation_does_not_start_a_waiter_hold`
  (`crates/motor-host/src/server/job/tests/heartbeat_tests.rs`),
  `cancelling_a_memory_waiter_releases_its_hold` and
  `queue_wait_limit_releases_the_memory_hold_without_extending_the_deadline`
  (`crates/motor-host/src/server/job/tests/deadline_tests.rs`).
- An ordinary job's budget is the request's explicit `queue_wait_limit_s`.
  Without one, the budget is 4 hours regardless of the job's execution
  timeout. See the [module configuration](module.md#configuration)
  for the rules and tests. Direct `ck motor run` gate jobs follow the same
  rules. A gate job does not shorten the budget of jobs behind it.
  Test: `worker_behind_gate_keeps_its_full_queue_wait_budget`.

## Preparing the checkout

A job that got its permits is prepared before its command starts: the runner
checks out the files, restores its access to them, snapshots sibling checkouts
and installs or fetches dependencies. The preparation keeps the permits and the
checkout until its thread returns.

- **Limit.** The whole preparation may take 15 minutes from its dispatch. The
  upload is over by then and has a stall limit of its own. At the limit the job
  ends `refused_before_start` / `workspace_setup_failed` with the detail
  `preparing the checkout stopped after 15 minutes in the step "<step>"`. Test:
  `a_preparation_at_its_limit_is_refused_and_frees_its_permits_and_checkout`.
- **Cancel.** A cancelled job is recorded at once as `cancelled` and never
  started, and its preparation is told to stop. Every other way a queued job can
  end stops it too. Test:
  `cancel_ends_a_preparation_and_frees_its_permits_and_checkout`.
- **Stopping.** Each subprocess of a preparation leads a process group. A stop
  sends SIGTERM to the group, SIGKILL to what is left five seconds later, and
  waits until the processes are gone. A helper unit is stopped through systemd. Waits for a lock
  that another preparation holds end too. A runner that is not root cannot
  signal the tools it starts through `sudo`; it waits for them, and one that
  doesn't end makes the preparation overdue. Tests:
  `a_stop_kills_a_command_that_ignores_sigterm_and_its_child`,
  `a_stop_ends_the_wait_for_a_lock_another_preparation_holds`.
- **Reset.** A stopped step can leave the checkout half done. The runner marks it
  and empties it before its next use, except for `target`, so the next build
  stays warm.
- **Overdue.** A preparation that has not returned one minute after its stop may
  still write to the checkout. Its permits and its checkout stay taken, the job
  gets its refusal, and the runner refuses new and queued jobs with
  `runner_full` until the preparation returns. It also reports the fact to
  `motor-host`, which withholds the readiness marker of a Boat sandbox and stops
  the VM of a job that has its own. Tests:
  `a_preparation_that_does_not_end_closes_the_runner_until_it_returns`,
  `an_overdue_preparation_withdraws_boat_readiness_and_tells_the_host`,
  `sandbox_ready_marker_is_withheld_while_a_setup_is_overdue`,
  `an_overdue_setup_stops_the_job_vm_after_its_terminal_or_a_short_wait`.

## Fixed-path build bases

Linux repositories can opt into `fixed_path_repositories` (repeated runner
`--fixed-path-repository` options with `--account-subject` and isolation;
Boat machines take the account from each job's lease instead).
The setting is off by default; Windows and macOS are unchanged. Before
deploying the runner on an unprivileged Linux host, reinstall its matching
permissions helper and sudoers rules even with no repository enabled. The
manual reinstall is not covered by a test. Option tests:
`test_fixed_path_disabled_runner_args_golden`,
`test_fixed_path_enabled_record_round_trips_and_renders`
(`script/tenant-provision/test_provision.py`),
`fixed_paths_require_subject_and_isolation_only_when_enabled`
(`crates/motor-runner/src/main.rs`).

Enabled jobs start at `/w/<account>/<repo-key>/<name>`, with the subject's `:`
replaced by `-`, the repository mirror key, and the repository root's basename.
Worktrees share the string, not the checkout. The caller alias remains;
`MOTOR_CALLER_WORKSPACE` gives its path. Streamed stdout/stderr are rewritten to
caller paths. Files the job writes, including logs, test reports and returned
files, and `workspace_changes` are not rewritten and can contain fixed paths.
Tests: `isolated_fixed_paths_share_pwd_but_not_concurrent_checkouts`
(`crates/motor-runner/src/tests/isolated_caller_roots.rs`, checks stream versus
artifact paths), `rewrite_pipe_eof_and_reattach_preserve_bytes_sequences_and_map`
(`crates/motor-runner/src/tests/monitoring.rs`). Returned-file and
`workspace_changes` non-rewriting are not covered by a dedicated test.

Trusted default-branch fills can publish a host- and account-local base at
`<state_dir>/build-bases/<repo-key>/current`, holding `target/` and `base.json`,
independent of the triggering worktree's parent. An eligible empty target gets
a copy-on-write reflink seed. Only that new seed gets the content-based time
step: unchanged tracked files and directories get the fill start time, changed
ones the time step's start time. A kept folder is never time-set. Tests:
`generation_store_ignores_triggering_worktree_parent`
(`crates/motor-runner/src/tests/base_publication.rs`),
`isolated_seed_base_is_warm_and_copy_on_write`,
`isolated_seed_old_dated_change_rebuilds_changed_crate_and_dependents_once`,
`isolated_seed_kept_folder_edit_and_revert_each_rebuild`
(`crates/motor-runner/src/tests/isolated_seed.rs`).
See [compile-cache.md](compile-cache.md#fixed-paths-and-local-build-bases) for
publication, compatibility and recovery, and
[job-isolation.md](job-isolation.md#39-fixed-checkout-paths-and-build-bases) for
the path contract.

An enabled repository with a desired default-branch tip gets a base fill when
the base is missing, at another tip or incompatible, at most once per six hours
since the last base fill started. The catalog persists that bound across
restart and eviction; a due base bypasses descriptor reuse and the
dependency-free shortcut, not fill authority or capacity rules. A tenant
without a remote-cache write key queues no fill. Tests:
`enabling_a_reusable_repository_and_dependency_free_graph_queues_one_fill`,
`source_only_tip_and_eviction_wait_six_hours_across_restart`,
`incompatible_or_unreadable_same_tip_records_refill_once_after_the_interval`,
`selector_is_ordered_and_keyless_tenant_has_no_candidates`
(`crates/motor-runner/src/tests.rs`).

## Disk admission

The runner checks free space on the filesystem holding its state before it
accepts an upload, and again before setup.

Tenant runners and other runners with `--free-space-eviction-bytes` set also
run the ordinary pressure pass every 30 seconds when below their eviction
goal, including while jobs run and during a drain. Running, queued, reserved,
admitting and preparing workspaces and the sibling repositories they check out
stay protected, as do sibling snapshots referenced by those jobs, reservations,
admissions or preparations, with the same quarantine ownership checks as at
admission.
An overlapping pressure pass skips the timer turn. Passes that evict nothing
stay quiet; otherwise one summary records bytes freed, eviction count and free
space before and after. Boat retains its separate reserve-file upkeep; macOS
VM runners clean up at Run admission and again before reserving a VM slot,
instead of using the timer. They delete idle canonical checkouts, then kept
build disks, then the preparation caches until there is room for the remaining
growth of running jobs' build disks, 128 GiB for each free slot, and 20 GiB to
spare. Build folders kept from before build disks go first, then build disks
least recently used first, with the one taking more host disk first among disks
last used at the same moment. A checkout with a job in progress keeps its disk.
Missing the eviction target logs a warning; Run admission still refuses if
actual free space is below 20 GiB after eviction.
Tests: `periodic_disk_pressure_evicts_idle_workspaces_while_a_job_runs_without_admission`,
`periodic_disk_pressure_keeps_reclaiming_during_drain`,
`periodic_disk_pressure_does_nothing_at_or_above_goal`,
`periodic_disk_pressure_skips_a_busy_pass`.

A workspace served through a caller root is checked and evicted on the
filesystem its host directory lives on, not on the caller's `/home`, which the
runner never writes. Admission and eviction decisions are otherwise identical,
and the catalog keeps the caller's `/home` path. See
[job-isolation.md](job-isolation.md#38-caller-root-mapping).

Linux host workspaces also retain their checkouts while trimming Cargo outputs:
after a job becomes idle, `--build-folder-cap-bytes` (default 64 GiB) drops only
incremental directories when allocated `target/` bytes exceed the cap. Periodic
maintenance sweeps each idle workspace at most once per day per runner lifetime.
It removes whole name/hash units only when every known output's atime is older
than 48 hours, keeping a full extra day beyond relatime's update interval.
Unknown files and symlinks are left alone; incremental crate directories are
aged independently. Boat skips atime sweeping because its disk uses noatime,
and retains its admission-time whole-workspace sweep. VM-backed jobs keep their
backend-specific disk policies.

The runner caches allocated workspace, target and incremental sizes in memory,
with a measurement time and completeness flag. Read-only walks refresh them
when a workspace becomes idle and populate missing entries lazily for ranking;
a restart starts with an
empty cache. Unreadable subtrees mark the estimate incomplete and log one
warning per walk. Read-only measurement never claims a workspace or changes
permissions.
Build-folder cleanup scans before claiming and repairs ownership only when it
has selected outputs to delete: repair transfers the target to the runner, so
the next job must repair it back to the job account. An incomplete estimate is
the exception: the guard, daily sweep and incremental pressure pass claim and
repair that workspace, then measure again before deciding what to remove. This
keeps jobs that narrow their target's permissions from hiding their disk usage.
The whole-workspace pass tries eligible complete estimates first, then repairs
unreadable workspaces one at a time, oldest first, and reranks their complete
sizes. It stops before repairing another workspace if the free-space goal is met.
Tests:
`disk_size_guard_drops_only_incremental_and_defers_queued_workspace`,
`disk_stale_unit_maintenance_deletes_whole_units_and_runs_once_daily`,
`cargo_units_group_hashes_outputs_and_scripts_without_following_symlinks`.

The build-folder cap and stale-unit sweep never touch a published base, nor
does whole-workspace eviction: bases live in the separate state-directory
store. Seeded targets are measured like other targets; allocated bytes count
shared reflink extents in full. Going over the build-folder cap drops only the
workspace's incremental directories, not its base. Test:
`cap_stale_sweep_and_whole_workspace_pass_leave_base_untouched`
(`crates/motor-runner/src/tests.rs`).

- The hard floor is `serve --free-space-floor-bytes N`, default 128 GiB
  (137438953472 bytes); 0 disables the check. The soft goal defaults to twice the
  floor; `--free-space-eviction-bytes N` explicitly sets a reclaim goal above it.
- Below the soft goal, cleanup has four passes: stale Cargo units, incremental
  state (largest cached incremental size first), whole workspaces and staging
  ordered by allocated bytes times idle milliseconds, descending, then published
  build bases (oldest last use first, skipping leased bases). Workspace sizes
  come from the in-memory cache; staging sizes are measured on each pass.
  Unreferenced sibling snapshots retain priority in the whole-tree pass.
  Each pass stops once the free-space
  probe reaches the soft goal; allocated bytes can double-count reflink extents.
  Workspaces used in the last 30 minutes remain protected above the hard floor;
  below it recent idle workspaces are eligible too. Tests:
  `disk_pressure_stale_pass_reaches_goal_without_dropping_incremental`,
  `disk_pressure_incremental_pass_prefers_largest_and_retains_workspaces`,
  `disk_eviction_bytes_times_idle_prefers_huge_workspace_over_older_small_ones`,
  `disk_soft_cleanup_evicts_lru_before_the_hard_floor`,
  `disk_soft_pressure_evicts_only_candidates_used_over_30_minutes_ago`,
  `disk_hard_pressure_evicts_recent_candidates_in_lru_order_until_soft_goal`,
  `disk_soft_cleanup_does_nothing_at_twice_the_floor`.
- The fourth pass runs before a `runner_disk_full` refusal, so reclaiming a
  base can admit the job when it reaches the goal. A seed lease protects the
  generation even if eviction already selected it; after release, a missing
  base is a normal cold-build fallback. Tests:
  `fourth_pass_evicts_oldest_base_after_workspaces_and_staging_before_refusal`,
  `seed_pin_racing_eviction_keeps_current_and_allows_cold_fallback_after_release`
  (`crates/motor-runner/src/tests.rs`).
- Per-job hosts copy an eligible warm checkout disk for a new worktree when
  forking is enabled; otherwise, or if no donor can be copied, the disk starts
  empty. The copy is made at the caller's first `have`, while the job is still
  queued, so a job that ends before its VM boots can leave a copied disk behind.
  That disk is evicted like any other idle one. Host storage admission evicts idle checkout disks, not build bases.
  Each host storage check stops starting new evictions after its 10-second
  budget, and a later admission can continue reclaiming space.
- In a job VM the disk holds only the incoming job's own checkout, which the
  passes above protect. So whenever free space is still under the soft goal,
  admission deletes that checkout's incremental state and then, if needed,
  its whole `target`, stopping at the goal; the checkout itself stays. This
  keeps a job from starting with only the floor left and failing mid-build.
  Shared tenant VMs don't do this. Tests:
  `job_vm_admission_clears_its_own_build_outputs_before_refusing_for_disk`,
  `job_vm_admission_clears_its_own_incremental_caches_under_the_eviction_goal`
  (`crates/motor-runner/src/tests/disk_pressure.rs`).

  On Linux runners that start a VM for each job, setup compares the checkout’s
  previous and incoming Cargo lockfiles. Before running the job, it removes
  cached build outputs for local crates whose versions changed or that were
  removed. Other crates stay cached. If either lockfile is unavailable or
  unreadable, setup skips this cleanup.
- If space is still under the floor, the job is refused before upload with
  `runner_disk_full`, with `free_bytes` and `floor_bytes` in the refusal. Tests:
  `disk_admission_refuses_typed_when_reflinks_reclaim_too_little`,
  `disk_full_wire_refusal_carries_tag_and_bytes_before_upload`,
  `disk_full_reaches_run_callers_with_known_reason_and_detail`
  (`crates/motor-module/tests/it/recovery.rs`).
- Cleanup never touches running or reserved workspaces, the workspace the
  incoming job needs, or its siblings. It removes only catalogued workspaces
  under the allowed roots (default `/Users`; add with `--workspace-root`, and a
  `--caller-root` adds its host directory too). It does not follow symlinks or
  cross mounts. Tests:
  `disk_eviction_skips_reserved_and_running_workspaces`,
  `disk_admission_preserves_incoming_ordinary_workspace_and_sibling`,
  `disk_admission_protects_canonical_alias_through_job_insertion`.
- A workspace served through a caller root counts like any other. Disk
  accounting, the free-space floor and the size/idle order all use the host directory
  that actually holds the trees, while the catalog keeps the caller's `/home`
  path. Eviction renames such a tree into the host directory's own trash, never
  the state directory's. Tests:
  `mapped_expiry_and_pressure_use_host_paths_and_private_trash`,
  `mapped_pressure_protects_active_host_claims_and_collects_fresh_trash_garbage`
  (`crates/motor-runner/src/tests/caller_trash.rs`); see
  [job-isolation.md](job-isolation.md#38-caller-root-mapping).
- The compile cache is evicted as a whole, and not while a fill is running;
  single entries are never deleted.

## Retention

- Job records, output and replay history are kept for 24 hours
  (`RETENTION_MS`), counted from the later of the job's end and the time in its
  UUIDv7 ID. After that, `attach` returns `history_expired`. Test:
  `expired_history_never_becomes_before_start_refusal`
  (`crates/motor-module/tests/it/recovery.rs`).
- Snapshot refs, completed transfers and integration tips are pinned for the
  same 24 hours, and while an active transfer or recorded workspace needs them.
  Test: `refused_transfer_survives_maintenance_and_restart_until_retention_expires`.
- A task workspace (the default) is deleted after 24 hours idle. A workspace
  marked `workspace_kind: head` survives idle expiry but can still be evicted
  under disk pressure. Tests: `head_workspace_survives_idle_expiry_and_task_defaults_expire`,
  `head_workspace_is_lru_evictable_outside_task_roots`.
- Output is kept in pages; when old output is evicted, replay starts with a
  `truncated_before_seq` boundary rather than silently skipping. See
  [wire-protocol.md](wire-protocol.md).

## Accounting

Completed Linux jobs record CPU time and wall time from systemd's own summary,
as `reservation_use` with `average_use_ppm` (1,000,000 is 100%). The runner's
status-protocol health payload
lists retained jobs that ran over ten minutes below 25% of their reservation.
Missing accounting is absent, never zero, and never delays the terminal record.
Tests: `long_eight_vcpu_job_under_one_core_is_persisted_and_reported`,
`blocked_or_invalid_accounting_never_delays_or_changes_terminal`.

That payload also reports each repository's reserved vCPU-seconds, finished
job count, jobs grouped by requested vCPU size, and queue-wait refusals in the
rolling 24-hour window.
Repositories are grouped by the basename of their main checkout, so its worktrees
share one total; the report is rebuilt from retained job records after restart.

The report adds optional host load, logical CPU threads, available memory,
held/capped vCPU permits (including workspace setup), and hourly queue-wait
percentiles and refusals. Disk free bytes and pending queue depth retain their
existing fields. Hourly counts use sixty minute buckets and reset on restart;
the nearest-rank p50/p90 use the same capacity wait as `started`, not time behind
another job in the same checkout. Empty windows report zero. Active jobs and
underused reservations are indexed on record saves, so probes do not scan all
retained records under the state lock. Tests:
`host_sample_parses_proc_load_threads_and_available_bytes`,
`health_reports_reserved_permits_pending_jobs_and_optional_wire_fields`,
`queue_wait_percentiles_and_refusals_expire_with_hourly_buckets`,
`started_is_recorded_only_after_setup_with_capacity_wait`,
`workspace_owner_wait_does_not_spend_queue_wait_budget`.
