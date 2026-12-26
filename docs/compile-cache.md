# Compile caches

Ordinary jobs can use their account's remote compile cache. A job may upload
new entries only when the account and its lease allow it. Boat jobs and ccache
stay read-only. The runner does not start background builds. Windows also uses
[per-workspace cache disks](windows-jobs.md#cache-disks).
Before `Started`, INFO logs identify the job's materialization start and finish,
each tree-access, dependency-mirror, and build-wrapper lock wait (start and elapsed
milliseconds), and the hand-off to execution. Wait messages do not include
checkout paths or command/environment contents. A start without a matching finish
names the last phase entered, but can also mean the daemon stopped before logging
completion; queue-wait time alone excludes materialization.
Test: `materialization_logs_identity_waits_and_failure_without_paths`
(`crates/motor-runner/src/setup_log.rs`).

## Reading

A Rust job can use the runner's rustc wrapper. A repository's
`build.rustc-wrapper` takes precedence; an empty value turns wrapping off. A
cache failure falls back to the compiler, but a genuine compiler failure is not
retried. Tests: `cargo_wrapper_configuration_obeys_ancestor_and_legacy_precedence`,
`unavailable_cache_server_runs_compiler_once`, and
`genuine_cached_compiler_failure_is_not_retried`.

sccache keys Rust results on compiler arguments, the working directory and
environment inputs. The job's Cargo output layout remains workspace-local.
Jobs inherit the nested-Cargo lock trap: a build script
starting another Cargo with its own `--target-dir` must remove
`CARGO_BUILD_BUILD_DIR` from that child command's environment. See
[job isolation](job-isolation.md) for the build-folder lock and workaround.

Isolated Linux Rust jobs get `CARGO_PROFILE_DEV_DEBUG=line-tables-only` and
`CARGO_PROFILE_TEST_DEBUG=line-tables-only`. Line-only debug info keeps file and
line numbers in panics and backtraces, but omits debugger variable and type
detail. A job wanting full debug info for a debugger or a tool that reads
variables sets `CARGO_PROFILE_DEV_DEBUG=true` (or its repository's profile sets
`debug`). macOS and Windows jobs are unchanged. Tests:
`linux_debug_defaults_keep_line_tables`,
`isolated_jobs_preserve_submitted_profile_debug`.

The shared decision injects neither variable if either is already in the
submitted environment, with any value, or if the checkout's root `Cargo.toml`,
`.cargo/config.toml` or legacy `.cargo/config` sets `profile.dev.debug` or
`profile.test.debug`. Package-level overrides still apply on top of the default
and do not opt out. Unparsable files log a warning and count as unset. Tests:
`either_submitted_debug_variable_suppresses_both_defaults`,
`root_manifest_profile_debug_suppresses_both_defaults`,
`cargo_config_toml_profile_debug_suppresses_both_defaults`,
`legacy_cargo_config_profile_debug_suppresses_both_defaults`,
`package_debug_overrides_do_not_suppress_profile_defaults`,
`unparsable_cargo_files_keep_debug_defaults`.

Only regular files of at most 1 MiB from the job snapshot tree are
inspected; symlinks and oversized files count as unset. Tests:
`symlinked_cargo_profiles_keep_defaults_without_following_targets`,
`symlinked_cargo_directory_keeps_defaults_without_following_targets`,
`oversized_cargo_profiles_keep_defaults`.

The wrapper strips `CARGO_INCREMENTAL` and `CARGO_BUILD_INCREMENTAL` before
sccache sees them, because by default it refuses to start when either is `1`. Test:
`incremental_variables_are_stripped_for_cached_compiles_only`.

## Job writes to the remote cache

On a registered Linux host running one VM per job, the runner reaches
the account's remote compile cache, an S3-compatible object store, through a
gateway that holds the account's keys. A job never sees a key: it gets a Unix
socket and dummy credentials. By default every job's socket is read-only and
only trusted fills write. An account can also let its jobs save their own
compiler results, so a cache miss in one job becomes a hit for the next.

### Setting and eligibility

The broker keeps a per-account job write setting, off by default. It is never
supplied by the client. When the setting is on, the broker adds the optional
signed `cache_write` claim to the job's run token; an absent or false claim
means read-only.

A job writes only when all of these hold:

- its execution's `cache_write` claim was true when the execution was first
  admitted;
- it runs on a registered host, not on Boat;
- the account's provisioned remote-cache keys include a write key;
- the [emergency write block](#emergency-write-block) is not set.

The decision is taken once, when the execution is first admitted, and never
from a later reconnect or attach token or from the client's Run frame. A later
token carrying the claim does not upgrade a read-only job, and a later token
without it does not downgrade a write-enabled one: to stop a running job's
writes, stop the job or set the block. A missing write key leaves the job
read-only; the gateway never borrows another account's key.

Only sccache writes. ccache keeps its read-only socket, Boat jobs never receive
the claim and refuse a token that carries it, and a runner too old to know the
claim ignores it and stays read-only. Writes are sccache's own uploads of
finished compiler outputs; nothing copies a build folder into the cache after
a job.

Every job of a write-enabled account can store any bytes under any sccache key
in that account's part of the store, including a key another repository of
the same account will ask for later. Create-only writes stop a job from
replacing an existing entry, not from planting a bad new one. An account that
needs a cache only trusted builds can fill leaves the setting off.

Tests: `eligibility_requires_host_permission_isolation_tenant_role_and_account_key`,
`first_job_record_fixes_access_despite_later_run_or_attach_tokens`,
`keyless_blocked_or_wrong_account_admission_cannot_be_upgraded_later`
(`crates/motor-runner/src/tests/tenant_cache_write.rs`),
`first_claim_ceiling_requires_explicit_permission_registered_host_and_no_block`,
`later_run_attach_or_block_change_never_replaces_the_first_claim_ceiling`
(`crates/motor-host/src/state/cache_write_tests.rs`), and the operator-only
`isolated_tenant_cache_writes_use_admitted_claims` and
`isolated_tenant_cache_denials_survive_later_credentials_and_attach`
(`crates/motor-runner/src/tests/tenant_cache_write_isolated.rs`).

### Create-only writes

A write-enabled job's sccache socket is a create-only socket instead of the
read socket, never in addition to it. Reads on it behave exactly as on a
read-only socket: they use the read key and the same read limits, and any
failure is a miss. The job's environment differs from a read-only job's only
in `SCCACHE_S3_RW_MODE=READ_WRITE`. That variable is not what grants writing;
the socket is.

Every upload a job sends is signed with the write key, and the gateway adds
`If-None-Match: *` to it, so the store creates the object only if no object of
that name exists. Conditional headers sent by the job are dropped, never
forwarded. Fills keep unconditional uploads, because they repair entries. The
socket refuses listing, deleting, and any other tool's or account's part of the
store, as every cache socket does.

The store's answer to a job upload decides what the job sees:

- Success: the object was created, and the answer is passed on.
- 412, the entry already exists: the job gets 200 with an empty body, and the
  upload counts as a duplicate. When the store answers before the job has sent
  its whole body, the gateway reads and discards the rest within the time
  limit, or else closes the connection; it never reuses a connection with
  unread bytes.
- 409 or any other failure: the job gets 503, and the upload counts as failed.
  The gateway never resends a body; a retry by sccache is a new upload and gets
  the condition again.

No job upload ever reaches the store without the condition, and there is no
fallback to overwriting. A store that cannot honour the condition must keep
job writes off; [verify the bucket before enabling writes](hosted-host.md#before-enabling-an-account).
Cancelling a job during an upload leaves no partial object, while entries from
the job's earlier compiles remain.

Tests (`crates/motor-runner/src/remote_cache/gateway/`):
`puts_sign_the_gateways_create_condition_and_ignore_the_jobs_conditions`,
`job_create_refuses_delete_list_and_prefix_escapes_without_contacting_the_store`,
`reads_share_job_and_gateway_caps_with_read_only_sockets`
(`job_create_tests.rs`), `fake_store_conditionally_creates_without_overwriting`,
`full_body_duplicate_is_empty_and_preserves_bytes_and_client_reuse`,
`early_answers_close_instead_of_reusing_unread_body_bytes`,
`non_success_answers_fail_once_without_replaying_the_body`
(`store_answers_tests.rs`).

### Per-job write budgets

The runner limits each write-enabled job's uploads. Each limit is a runner
`serve` option:

| Option | Default | Limits |
| --- | --- | --- |
| `--remote-cache-max-job-put-objects` | 5000 | Objects a job may upload |
| `--remote-cache-max-job-put-bytes` | 8589934592 (8 GiB) | Bytes a job may upload |
| `--remote-cache-max-job-puts` | 16 | Uploads a job may have in flight at once |

The defaults never refuse an ordinary build but stop a runaway job. Tenant
The helper supplies cache credentials; these budgets apply to each ordinary job.

Before any byte goes to the store, an upload reserves one object and its
stated length. An upload that would pass either total, or the in-flight limit,
gets 503 without contacting the store and counts as refused. Duplicates and
failures keep their reservation, so repeated duplicates stay bounded; an
in-flight slot frees when its upload ends. The budget belongs to the job id
and holds across all of the job's sockets, connections and key rotations.
sccache's `.sccache_check` test object does not use up the object or byte
budget, but is still create-only and still subject to the block. Fills have no
job budget. After a refusal the job keeps reading the cache and compiles the
entry itself, uncached. These are per-job limits; there is no per-account write
budget.

Tests (`crates/motor-runner/src/remote_cache/gateway/write_budget_tests.rs`):
`runner_settings_supply_gateway_write_limits`,
`object_budget_survives_connections_socket_replacement_and_key_rotation`,
`byte_budget_checks_content_length_and_rejected_puts_reserve_nothing`,
`duplicates_and_failures_keep_object_and_byte_reservations`,
`simultaneous_puts_never_overshoot_object_or_byte_budgets`,
`concurrent_put_cap_spans_sockets_and_rotation_and_releases_on_completion`,
`sccache_check_is_create_only_but_exempt_from_object_and_byte_budgets`,
`fill_puts_ignore_all_job_write_limits`.

### Emergency write block

The block is a host-wide switch that only takes writing away; it can never
grant it. The operator sets and clears it through `motor-host`, which records
it so that it survives a restart; see
[the operator steps](hosted-host.md#job-writes-to-the-remote-cache). While it is
set, new admissions are read-only, and every running job VM's runner
is told to refuse job uploads. From the moment a runner acknowledges, its job
uploads get 503 without contacting the store and count as refused. An upload
still sending its body is aborted before the last byte, so no partial object
becomes visible; an upload already fully sent completes. Reads and fills carry
on. Clearing the block restores writes for jobs that were admitted with them.

Tests: `block_between_keepalive_puts_denies_checks_and_clearing_restores_writes`,
`acknowledgement_closes_partial_upload_before_last_byte_and_never_publishes`,
`fully_sent_put_waiting_for_store_response_completes_while_blocked`
(`crates/motor-runner/src/remote_cache/gateway/write_block_tests.rs`).

### Counters

The gateway counts each job's accepted, duplicate, failed and refused uploads,
and the bytes of accepted uploads. At job end they join the job's remote cache
totals as `puts_accepted`, `puts_duplicate`, `puts_failed`, `puts_refused` and
`put_bytes_accepted`, and `motor-host` logs them by job id with the existing
hit and miss counts. Fields that are zero are omitted, so a read-only job's
totals look exactly as before. Like the hit counts, these are best-effort
figures reported by the runner, not usage or billing data. Test:
`job_totals_include_refusals_and_survive_new_bindings_and_key_rotation`
(`crates/motor-runner/src/remote_cache/gateway/store_answers_tests.rs`).

## Fixed checkout paths

The optional path policy for a Linux job VM comes from the root-owned helper
configuration. See [the isolation contract](job-isolation.md#39-fixed-checkout-paths)
and [job VM settings](hosted-host.md#helper-job-vm-settings).
Enabled jobs run at `/w/<account>/<repo-key>/<name>`. The account is
the subject with `:` replaced by `-`; the key is the repository's mirror key
and the name is its root basename, never the worktree name. Each job still has
its own checkout and target, with the caller workspace as another alias.
`MOTOR_CALLER_WORKSPACE` gives the job that caller path. Streamed stdout/stderr
replace fixed paths with caller paths, but files the job writes (including
logs, test reports and returned files) and `workspace_changes` are not
rewritten and can contain fixed paths. Tests:
`fixed_paths_use_repository_identity_not_worktree_or_cwd`
(`crates/motor-runner/src/caller_path.rs`),
`isolated_fixed_paths_share_pwd_but_not_concurrent_checkouts`
(`crates/motor-runner/src/tests/isolated_caller_roots.rs`),
`rewrite_pipe_eof_and_reattach_preserve_bytes_sequences_and_map`
(`crates/motor-runner/src/tests/monitoring.rs`). Returned-file and
`workspace_changes` non-rewriting have no dedicated test.

Basename collisions with siblings use the legacy path layout, without rewrite
or output rewrite. Build-directory preparation treats Cargo's dependency-information
(`.d`) files as belonging to this checkout when they name the fixed checkout
or sibling aliases, and only when the fixed plan exists; otherwise it uses the
legacy caller roots. Tests:
`prepare_keeps_fixed_checkout_and_sibling_dep_info`,
`disabled_and_colliding_jobs_use_only_legacy_prepare_roots`
(`crates/motor-runner/src/cargo_build_dir.rs`),
`rewrite_launch_map_pairs_checkout_and_siblings_and_omits_fallback`
(`crates/motor-runner/src/tests/monitoring.rs`). Disabled systemd unit arguments
remain byte-identical: `job_unit_commands_match_the_pinned_argv`
(`crates/motor-runner/src/isolation/command_golden_tests.rs`).

Build-folder upkeep handles Cargo's v1 layout (including 1.99) and v2 layout
(1.100): rustc dep-info lives in `<profile>/deps/*.d` on v1 and
`<profile>/build/<package>/<hash>/out/*.d` on v2. A checkout-relative source or
a source under a live checkout/sibling root keeps the folder; only positively
foreign dep-info permits removal. Unknown, unreadable or oversized dep-info
does not prove a folder foreign. The one-time legacy migration skips v2 and
mixed-layout profiles. The 48-hour stale-unit sweep also visits the runner's
`bd/<2 hex>/<14 hex>/` roots. On v2 it treats each hash directory's outputs,
fingerprints and build-script state as one unit; a recent member retains the
whole unit, while unknown names and symlinks are not candidates. Empty
directories use modification time rather than access time, so maintenance's
own directory reads cannot keep an otherwise-stale unit warm. Tests:
`captured_layouts_keep_live_checkouts_and_remove_only_proven_foreign`,
`migration_keeps_v2_live_data_even_with_legacy_profile_sentinels`
(`crates/motor-runner/src/cargo_build_dir_tests.rs`),
`captured_v2_units_are_indivisible_and_recent_members_keep_live_outputs`,
`captured_layouts_are_swept_inside_only_physical_workspace_hash_roots`,
`v2_empty_out_stays_stale_across_both_deletion_scans`
(`crates/motor-runner/src/cargo_gc.rs`).

### Boat machines

A Boat machine runs one job after another for one account.
It keeps the last checkout. When the next job comes from another
folder of the same repository, admission renames that checkout to the new
folder's place before it frees space, and the ordinary reuse of a checkout
follows: changed files are written with new times, unchanged files keep theirs,
and `target/` stays. Both folders' jobs see the fixed path, so Cargo rebuilds
only what changed. The older folder can take the checkout back the same way.
The conditions are in
[job-isolation.md](job-isolation.md#39-fixed-checkout-paths),
item 3.9.9. Test: `the_next_folder_compiles_only_what_changed`
(`crates/motor-runner/src/tests/boat_checkout.rs`).
