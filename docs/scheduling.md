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
repair (raise `jobs_min_bytes` and run `hosted_host.py apply-jobs-slice`; see
[Host capacity](hosted-host.md#host-capacity));
this is a host setup fault, not a full runner. The declared minimum is
separate from the combined Linux and Windows slice maximum. Without a
declaration, Boat and other host-backend instances admit jobs with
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
- On Windows, each Hyper-V slot runs at most one job; see
  [windows-jobs.md](windows-jobs.md).

## Queue order

On Windows and macOS, a checkout runs one job at a time. Its oldest waiting job
is its head; the dispatcher chooses among heads:

1. Gate jobs (direct `ck motor run` jobs, marked only when both sides negotiated
   the `gate_jobs` capability), in arrival order. Test:
   `gate_gets_next_eight_permits_before_older_workers_and_later_gates`,
   `gate_mark_is_honored_only_after_capability_negotiation`.
2. Heads that have waited 60 seconds or more, oldest first.
3. Newer heads, rotating between workspaces by least recent dispatch.

Jobs from push gates go ahead of ordinary jobs, but only of those that have
waited less than 10 minutes. An ordinary job that has waited 10 minutes takes
its turn by arrival among the gate jobs, so gate traffic can't hold it back
until its queue wait runs out.

Linux gate submissions take host-only leases unless explicitly opted in with
`ck motor run --allow-spill`. They carry the same `run.gate_job` mark through motor-host. The mark
does not affect broker placement. On a Linux host priority applies to jobs
waiting for the same checkout disk.
Explicit repository routes still take precedence. Gates have a 12-hour
queue budget; `no_host_fits` returns a typed refusal rather than sending the job
to a direct runner.
Hosted Linux jobs from one checkout run on up to four server-side copies of the
checkout and wait for a checkout copy only when all four are busy. Until a job
has a server it can change to a copy that became free. macOS and Windows jobs of the same checkout don't count, because their machines keep only
one copy. Waiting for
the broker to report that a busy checkout copy is free again does not spend the
job's queue-wait budget, whether the limit is explicit or the 12-hour default.
Tests: `fleet_gate_takes_a_host_only_lease_and_sends_the_gate_mark`,
`macos_and_windows_jobs_keep_the_first_hash_and_take_no_linux_copy`,
`fleet_gate_allow_spill_keeps_gate_priority_and_respects_network_veto`,
`linux_exec_refusals_and_followups_never_reach_a_direct_runner`.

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
- The limit covers all waits for capacity together. `ck-motor` stores what a job
  has spent whenever its clock starts or stops, and every three minutes while it
  runs, so another booking or a restart of `ck-motor` continues it. A computer's
  sleep doesn't count as waiting: after a restart only what is stored and the time
  since then count, and while `ck-motor` runs, a gap of more than ten minutes
  between two requests counts as ten. The time in which `ck-motor` is stopped
  counts, also if the computer sleeps in it. The clock stands still while the broker reports a
  busy checkout, and stops when a server is granted. That server gets only the
  seconds that are left, also when there are none: then the job starts only if it
  can start at once. `ck motor list` shows the same end, and none while the clock
  stands still. For a job stored by an older `ck-motor`, all the time since its
  submission counts after a restart. When nothing is left after a restart, a job
  that was never sent still asks the broker once. Tests:
  `a_granted_server_gets_only_what_is_left_of_the_queue_limit`,
  `another_booking_continues_the_queue_limit_of_the_first`,
  `a_night_of_sleep_is_not_waiting_time` (`crates/motor-module/src/hosted/queue_budget.rs`),
  `a_restart_continues_the_queue_limit_without_the_checkout_wait`
  (`crates/motor-module/src/motor/fleet_capacity_tests.rs`),
  `expired_hosted_restart_probes_and_waits_for_a_busy_checkout`
  (`crates/motor-module/src/motor/restart.rs`).
- If the broker doesn't answer the first request of a new job, `ck-motor` gives up
  after 60 seconds. Once the broker has given one real answer, an outage no longer
  ends the job, and neither does an account service that has no token for the
  moment. `ck-motor` asks again after 1, 2, 4 and up to 30 seconds, with the same
  lease body and queue key, so the job keeps its age. The queue-wait clock runs
  during the outage, also if it stood still for a busy checkout before, and the end
  of the limit ends the job as `unreachable`. Meanwhile the wait text is
  `CortexKit (can't be reached since HH:MM UTC)`, which `ck motor run` prints too,
  and the final detail names the same time, and the account service if that gave no
  answer. If the broker had booked a server and its reply was lost, it gives the
  booking up after a while, because the server heard nothing of the job. The job
  then gets a new booking under the same queue key, and that doesn't count as a
  failed attempt at a server. Tests:
  `a_job_in_line_outlasts_five_minutes_without_the_broker`,
  `a_job_in_line_outlasts_a_booking_that_the_broker_gave_up`,
  `an_outage_ends_a_job_in_line_only_with_its_queue_limit`,
  `broker_500_outage_exhausts_sixty_second_bound`
  (`crates/motor-module/src/hosted/tests/broker_outage.rs`),
  `a_resumed_job_that_gets_no_token_names_the_account_service_at_the_end`
  (`crates/motor-module/src/hosted/tests/account_outage.rs`),
  `run_shows_an_outage_and_afterwards_the_wait_for_a_server_again`
  (`crates/motor-module/src/cli/queue_tests.rs`).
- A granted server that can't be reached, for example because its agent restarts,
  is tried again under the same lease after 1, 2 and then every 4 seconds. The
  queue-wait clock runs meanwhile. Nothing has been sent to the server then, not
  even the lease's token. The token is good for five minutes, and the upload needs
  the last two. So after three minutes the job gives the booking back and waits for
  any server again, at most twice. A proxy that doesn't answer counts as such an
  outage too. A proxy that refuses the connection, or wants another name and
  password, ends the job after three attempts. Tests:
  `a_server_that_restarts_for_ten_seconds_still_gets_the_job`,
  `a_job_leaves_a_server_that_it_cannot_reach_before_its_lease_ends`
  (`crates/motor-module/src/hosted/tests/server_outage.rs`),
  `only_a_proxy_that_refuses_ends_the_attempts_at_a_server`
  (`crates/motor-module/src/hosted/proxy.rs`).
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
  job, so a job whose turn comes after its limit is never set up. Waiting for
  finished jobs' returned files to free their storage budget counts too, even
  when nothing runs. A job that can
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
  with `ran: none` and zero usage. Once the VM boots, the job gets 20 more
  minutes for boot, upload and preparation, because a job that waited long has
  only seconds of its budget left. While an upload moves, this time doesn't run.
  A Run with a queue-wait limit above 24 hours is refused as `request_rejected`.
  Tests: `prestart_deadline_uses_validated_run_queue_budget` and
  `an_upload_that_moves_does_not_spend_the_time_to_prepare`
  (`crates/motor-host/src/server/job/tests/deadline_tests.rs`).

  In per-job mode, a job waiting for its checkout disk starts only if there is
  enough time left in its [billing window](hosted-host.md#the-billing-window) to
  boot the VM, run for the full job limit, and report usage. Otherwise it ends as
  never started and ck-motor books it again.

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
  Without one, the budget is 12 hours regardless of the job's execution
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
- **Reset.** A stopped step can leave the checkout half done, and so can a
  machine that goes down. The runner therefore marks the checkout before it
  changes anything in it, and removes the mark after its last change. On a job's
  own machine it flushes that machine's disk before that. This covers the end of
  the job's machine; after a power loss of the server the mark can be missing.
  Every preparation compares the checkout with the snapshot in any case. A checkout that is
  still marked when the next job needs it is emptied first, except for `target`,
  so the next build stays warm. Test:
  `a_checkout_whose_preparation_died_with_the_machine_is_started_anew`.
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

Fixed checkout paths are described in [job isolation](job-isolation.md#39-fixed-checkout-paths).
A Linux worktree can fork an eligible checkout disk when enabled; see
[New per-job worktrees](hosted-host.md#new-per-job-worktrees).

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
maintenance sweeps each idle workspace at most once per day. The time of the
last sweep is kept with the workspace, so a runner that starts for one job only
doesn't repeat it.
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
`stale_unit_maintenance_runs_once_daily_across_runner_starts`,
`cargo_units_group_hashes_outputs_and_scripts_without_following_symlinks`.

The build-folder cap and stale-unit sweep never touch a published base, nor
does whole-workspace eviction: bases live in the separate state-directory
store. Seeded targets are measured like other targets; allocated bytes count
shared reflink extents in full. Going over the build-folder cap drops only the
workspace's incremental directories.

- The hard floor is `serve --free-space-floor-bytes N`, default 128 GiB
  (137438953472 bytes); 0 disables the check. The soft goal defaults to twice the
  floor; `--free-space-eviction-bytes N` explicitly sets a reclaim goal above it.
- Below the soft goal, cleanup first sweeps stale Cargo units, then drops
  incremental state (largest cached size first), then evicts idle workspaces
  ordered by allocated bytes times idle milliseconds, descending.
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
- Per-job hosts copy an eligible warm checkout disk for a new worktree when
  forking is enabled; otherwise, or if no donor can be copied, the disk starts
  empty. The copy is made at the caller's first `have`, while the job is still
  queued, so a job that ends before its VM boots can leave a copied disk behind.
   That disk is evicted like any other idle checkout disk.
  Each host storage check stops starting new evictions after its 10-second
  budget, and a later admission can continue reclaiming space.
- In a job VM the disk holds only the incoming job's own checkout, which the
  passes above protect. So whenever free space is still under the soft goal,
  admission deletes that checkout's incremental state and then, if needed,
  its whole `target`, stopping at the goal; the checkout itself stays. This
  keeps a job from starting with only the floor left and failing mid-build.
   Tests:
  `job_vm_admission_clears_its_own_build_outputs_before_refusing_for_disk`,
  `job_vm_admission_clears_its_own_incremental_caches_under_the_eviction_goal`
  (`crates/motor-runner/src/tests/disk_pressure.rs`).

  On Linux runners that start a VM for each job, setup compares all tracked
  `Cargo.lock` files of the checkout’s previous and incoming snapshot. All Cargo
  projects of a checkout build into its top `target` folder. Before running the
  job, setup removes cached build outputs there for local crates whose versions
  changed or that were removed. In doubt they stay: if any lockfile still has an
  earlier version of the crate, if a lockfile that had the crate is gone, or if
  the name also belongs to another package. Other crates stay cached. If a
  lockfile is unreadable, or there are more than 128, setup skips this cleanup.
  Test:
  `setup_sweeps_the_crates_of_every_lock_file_unless_one_still_has_the_version`
  (`crates/motor-runner/src/version_sweep_tests.rs`).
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
