# The ck-motor module

`ck-motor` is motor's client. It runs on the caller's machine as a reserved module
of the CortexKit daemon (SubC). It receives `exec-remote/v1` requests, captures a
snapshot of the caller's checkout, and uses a broker lease to send the snapshot
and command to a runner. This document covers how the module is installed,
who may call it, how it authenticates to the runner, and what it stores.
[ARCHITECTURE.md](../ARCHITECTURE.md) shows where it sits in the whole system;
[snapshot-contents.md](snapshot-contents.md) defines what it captures.

The daemon, its callers and the credential vault are separate CortexKit
components. They do not ship in this repository.

## Placement

- Module ID `motor`, installed as a reserved module, not a shell-accessible
  provider.
- Program: the absolute installed path of the `ck-motor` binary, built with
  `scripts/build-ck-motor-card.sh`. Do not point
  the placement at a binary inside a development checkout.
- Arguments: `--subc <daemon-connection-file>`. The daemon also passes
  `--config <config home>/cortexkit/motor.jsonc` for rollback. The current module
  checks the path but never opens it.
- Environment: the daemon supplies `SUBC_MODULE_ID=motor` and the launch
  nonce. `PATH` must reach `ssh` and `git`. `HOME` and `XDG_DATA_HOME` locate the
  development storage fallback. No runner secret is passed in the environment.
- The module registers not ready with a settings-independent manifest. It
  waits for settings and keeps trying if it cannot open the build history for
  now. If the history is damaged or was written by a newer version, Remote
  Builds refuses build requests, its health shows the reason, and the saved
  history stays unchanged. Builds that already run on a server go on.
- Vault permission: the manifest's `provider_declarations` ask the credential
  vault for one thing, an account token for the audience `cortexkit-runners`, so
  a new computer needs no grant made by hand. The module's own secrets need no
  grant. Test: `every_manifest_declares_only_the_runner_account_token`.
- Operations: `exec.run`, `exec.attach`, `exec.cancel`, `exec.status`
  and `remote_builds.eligibility`.
- Requires SubC daemon **0.36.35 or newer**. The module uses subc-client-rs
  0.32.4 with subc-protocol 0.33.0, subc-transport 0.14.0 and subc-os 0.1.19.
  Install through the ck-motor card placed by SubC; replacing the binary does
  not upgrade an older daemon's protocol support.

The card build helper fetches `origin`, requires a clean checkout whose HEAD is
reachable from `origin/main` (older mainline commits are allowed for rollbacks),
and builds for the host. It prints the commit, whether it is the mainline tip,
the binary path and its SHA-256. Signing and staging the card remain manual.
It sets `MOTOR_BUILD_COMMIT` to the full Git SHA for `--version`, and supplies
`CK_BUILD_GIT_SHA`, `CK_BUILD_GIT_STATUS` (`clean`) and `CK_BUILD_LOCK_DIGEST`
(the SHA-256 of the workspace `Cargo.lock`) for manifest provenance. No Cargo
build script derives these facts. Direct development builds without these
variables report `unknown commit` and the existing unknown manifest provenance.

`ck-motor --ck-domain` prints one line for the `ck` launcher, and
`ck motor run` (`ck-motor run`) submits one job from a script,
`ck motor attach JOB_ID` reconnects to it, and `ck motor cancel JOB_ID` stops it;
see [Direct runs](#direct-runs).

Run `ck motor --help` or `ck-motor --help` to list the commands, module-launch
flags, and standalone modes. Each command or mode has its own `--help` (also
`-h`), for example `ck motor hosted-check -h` or `ck-motor --manifest --help`.
The launch flags `--subc`, `--config`, and `--dev-config` share one help page.
Help prints usage and option descriptions to stdout and exits 0 without
contacting the daemon, even if other arguments are invalid. An argument error
prints one line to stderr with a pointer to the relevant help and exits 204.

### Job placement

`ck-motor` requests a signed lease for `linux-x64`, `macos-arm64`, or
`windows-x64`. The broker places the job on an eligible registered host.
`ck-motor` connects over TLS and checks the host's public key against the TLS
pin in the broker's grant before presenting the lease to `motor-host`.

For macOS and Windows, the broker selects a host running `motor-host` in
local-runner mode (`"mode": "local_runner"`). The broker limits placement to
eligible accounts, and `motor-host` independently checks the subject of each
run or attach lease against its non-empty `local_runner.accounts` list of
`acct:` or `org:` subjects. The host relays requests and job records on local
channels to `motor-runner`, which starts one VM per job. Attach and cancel
return to the same job; reconnecting or restarting the module does not run
the command again.

macOS and Windows jobs run offline whatever the network settings say. They
require a timeout of 10–21,600 seconds and paths that pass the [hosted checkout path checks](#checkouts-and-wsl).
They do not spill to Boat. If the broker refuses the platform or cannot fit the
requested size, `ck-motor` reports `hosted_platform_unsupported` or
`hosted_no_host_fits`, with the broker's reason and size details when provided.
It does not retry at a smaller size, fall back to another transport, or upload
the snapshot.

A temporary capacity wait during hosted placement uses the job's queue-wait
budget. If the budget runs out waiting for capacity, the job ends as
`refused_before_start` with reason `queue_wait_exceeded`, just as it does
when its wait in a machine's queue runs out.

### Dispatch capacity and route ordering

The SDK has two independent handler pools: 256 long-held slots for `exec.run`
(both agent and direct calls) and `exec.attach`, and 64 default slots for short
operations such as status and cancel. Attach replays records and then follows
the job through its terminal record, so it belongs in the long-held pool too.
The classifier peeks at the compact JSON envelope's `op` or `method` prefix;
the direct CLI's secret-first attach envelope is also recognized. It never
decodes command parameters on the connection's frame reader. AFT serializes
`serde_json::to_vec(&json!({"method": method, "params": params}))`, so its run
and attach operation names precede params, including on keyed resubmissions.
The closing quote and following comma or object end delimit the operation;
names such as `exec.run_x` and `exec.attachment` use the default pool.

The 256 slots are a dispatch budget, not a job-capacity limit: the broker
places jobs and hosts and runners enforce admission. Above 256 open streams
the SDK waits in the long-held pool, not the default pool; multiple attaches
per job can consume that headroom. The SDK warns after two seconds waiting and
immediately answers a request cancelled while waiting. Hosted capacity
refusals retain their `hosted_*` cause. Runner-originated refusals keep the
runner's detail.

The management surface declares `stateless_parallel`, allowing 1024 in-flight
requests per route instead of `module_managed`'s 32. **There is no FIFO
submission or completion guarantee within a route.** Job-specific follow-ups
use an explicit job ID; run mints it and registers the job before publishing
acceptance.
Callers learn the ID from the stream, not from submission order. Attach waits
for submission to settle; explicit `exec.cancel` persists cancellation intent
even while the runner is admitting the job.

A caller that opts into progress with `progress: true` receives a progress record
as soon as the job ID exists, before `Accepted`. That first record carries
`job_id` and is exempt from the usual progress timing: later records wait until
the current phase has lasted two seconds and are at least ten seconds apart.
They keep carrying the job ID. Callers that do not opt in receive no progress,
and attach does not replay progress records.

As soon as ck-motor needs nothing more from the caller's folders, an opted-in
caller receives one more progress record outside that timing. It carries
`inputs_captured_at_ms`, the Unix time in milliseconds at which the copy was
finished, and so does every later progress record of the job. From then on the
caller may edit the checkout and its siblings, and may remove the checkout if it
is a linked Git worktree; [snapshot contents](snapshot-contents.md#5-consistency)
gives the full rule. ck-motor stores the time with the job, so it survives a
restart. `exec.attach` to an unfinished job that has the time starts with a
progress record carrying it, if the job was submitted with `progress: true`. A
keyed resubmission that sets `progress: true` receives it right after its
`Accepted`. When no wait is known for the attached job, for example because it
already runs, that record says `placement_wait` with no elapsed time or detail.
A record without the field means that the time is unknown. The field is
display-only and never an input to retry, cancellation or routing. Tests
(`crates/motor-module/src/motor/inputs_captured/tests.rs`):
`the_copy_is_announced_before_timed_progress_and_repeated_on_every_later_record`,
`an_attach_after_a_restart_starts_with_the_stored_time`,
`a_keyed_resubmission_learns_of_the_copy_right_after_its_acceptance`.

While ck-motor sends Git history to the runner, progress shows how much it has
sent out of the total. If the upload stalls because the job is waiting in the
runner's queue, or once it finishes, progress shows the queue status again.

After `Accepted` and until `Started`, an opted-in caller also receives
display-only `queue_wait` progress each time what the queued job waits on
changes, and never while it stays the same. `waiting_on` is `checkout` when
another job holds the same checkout on Windows or macOS, or the same copy of
the checkout on hosted Linux. It is `sibling_checkout` for a sibling checkout,
`capacity` for runner permits and other capacity waits, `memory`, or
`checkout_disk`; it is absent for any other wait. `blocker_job_id` names the
job holding the checkout, and only ever a job of the same account.
`jobs_ahead` is the runner's live count of jobs it will start before this one;
it is present only when the runner reports it (0 means next), and a new count
is a change that sends a new record. A job that reports no queue status sends
no `queue_wait` record. These fields are never an input to retry, cancellation
or routing.

Once the job has its machine, the runner prepares the checkout there before the
command starts. An opted-in caller then receives display-only progress with the
phase `prepare` whenever the step changes, and at most once a minute while it
stays the same. `detail` is the step alone, for example `installing packages`,
and the elapsed time covers the whole preparation so far. The record always
follows `Accepted` and never `Started`. `ck motor run` prints it as
`preparing the checkout: installing packages`. An older runner doesn't report
the step, and the caller sees the queue status as before. Tests:
`prepare_names_each_step_after_accepted_and_repeats_it_once_a_minute`,
`hosted_setup_heartbeats_reach_the_caller_as_prepare_progress`
(`crates/motor-module/src/motor/progress_tests.rs`), and
`preparation_prints_its_step_and_silences_the_polled_wait`
(`crates/motor-module/src/cli/queue_tests.rs`).

For broker-leased jobs, `Accepted` includes display-only `placement` with a
`provider` and, when available, a `host`. macOS and Windows jobs name only the
provider, never the host. Registered hosts use provider `first_party` (the
broker's grant names a provider only for overflow sandboxes, so a grant without
one is a registered host); overflow sandboxes use
provider `overflow` and omit the host. Placement is never a routing or retry
input and is preserved when `Accepted` is re-sent for a keyed submission. A
reattach that has no stored `Accepted` has no placement metadata.

`exec.cancel {job_id}` can stop a job that is still waiting for placement. When
no Run was sent to a runner, the job ends `cancelled` with `ran: none`. An
in-flight lease request is allowed to reply so any booked lease can be released
or finished; dropping its connection would not roll back the booking. Once a
Run may have reached a runner, cancellation follows the runner's terminal
instead of claiming the job never ran. A cancel of a job that this client
has no record of answers `motor_job_not_found`, which is final: a record outlives
its job. Detaching a stream still leaves the job
running.

When a lease request is waiting on the connection, cancellation sends a release
immediately and listens for the reply for up to ten seconds. A release can
arrive first, so a late grant, provisioning reply or missing reply needs a
second release or a finish report. Tests:
`cancel_releases_a_held_request_before_the_broker_replies`,
`cancel_releases_again_after_a_late_grant_or_provisioning`,
`cancel_releases_again_if_the_held_reply_never_arrives`.

For a hosted upload blocked before VM boot, cancellation closes the upload before its sole owner reconnects, and the host returns `cancelled` with `ran: none` only while its interrupted-upload result remains unobserved and unreported (tests: `queued_full_spool_cancel_detach_uses_one_connection_and_replays_no_start`, `interrupted_upload_cancel_preserves_already_delivered_terminal`, and `interrupted_upload_cancel_preserves_usage_already_reported`).

If the host instead reports `transfer_interrupted` with `ran: none` after a
cancel was requested, ck-motor records the job as `cancelled` with `ran: none`,
keeps the host's detail, and finishes a Boat booking as `cancelled`. This also
applies when ck-motor restarted in between (tests:
`cancel_during_a_cut_upload_never_books_again`,
`cancel_during_a_boat_upload_reports_cancelled_to_the_caller_and_the_broker` and
`an_upload_cut_by_a_cancel_is_stored_as_cancelled`).

AFT, the agent tool, currently uses one connection and one route per remote job
(at most two or three calls in flight). Its live cancellation sends a Cancel
frame on the run subscription and immediately follows with attach, or status
before it knows the job ID, on the same route. That Cancel detaches the stream, not the job;
the follow-up does not depend on executing first or last. Restart cancellation
uses explicit `exec.cancel {job_id}` on a fresh connection. Neither pattern
needs FIFO, and `stateless_parallel` avoids a latent bottleneck for other
callers that multiplex jobs.

`ck health motor` verbose metrics include compact
`request_pools.default` and `request_pools.long_held` objects with `in_use`,
`limit`, `waiting`, and nullable `oldest_wait_ms`. These are live in-memory
snapshots, not runner probes or per-request lists; they add only a few hundred
bytes to the module's bounded health cache (16 KiB maximum). The SDK separately
degrades health when a full pool has waited more than two seconds.

`ck health motor` describes remote runs from the caller's machine, not the
hosted infrastructure. Its detail and metrics name that machine, report daemon,
connection and sign-in readiness, and summarize `linux`, `windows` and `macos`
in text as `available`, `busy` or `unavailable` with an actionable reason.
The machine name appears once, and zero counts are left out. Machine-readable
status retains `busy (queueing)` and the complete per-platform counts.
On all three platforms, **available (requests accepted)** means the broker
accepts this machine's account bearer, not that the account is eligible for
the platform or that capacity is guaranteed. A current placement or capacity
wait from this machine makes that platform busy.

The `machine.jobs` metric counts only jobs retained by this installation, per
platform, as `running`, `waiting_for_capacity` or `unknown`. A job that already
has its server and waits there for free memory counts as waiting for capacity too.
Workspace, upload and setup waits are not capacity waits. Unconfirmed job states are counted as
unknown rather than silently reported as idle; an unsampled or expired job
snapshot is null. No host names, slot counts, VM state, host memory, host disk,
repository usage or historical queue percentiles enter module health, including
its machine-readable metrics. Tests:
`health_hides_retained_host_leases_from_text_and_metrics`,
`machine_counts_only_its_jobs_per_platform_and_live_capacity_waits`,
`job_counts_distinguish_capacity_from_workspace_and_historical_waits`,
`fleet_workspace_busy_outlasts_queue_limit_and_still_places`.

Until the first account check after a start has answered, for at most 40 seconds,
the sign-in reads `not confirmed yet; checking`, and no text asks to sign in. Test:
`an_unanswered_first_check_asks_nobody_to_sign_in`.

Availability comes from a read-only `GET /v1/tenant` with the account bearer.
The sampler caches the account result between checks, which run at most once
every five minutes. Machine-job samples run every 15 seconds. The sampler does
not poll individual runners for platform capacity. The Linux aggregate
`exec.status` placeholder is not a health sample.
Test: `health_sampler_keeps_the_account_result_for_five_minutes`.

If an authorized run or attach handler sees a long-held operation that the
prefix classifier put in the default pool, it increments
`request_pools.long_held_fallbacks_total` (since module start). This catches
unexpected serialization, such as params appearing before method. A WARN
names the operation and first envelope key, at most once per minute across
the module; every fallback still increments the counter. The key is decoded
only in the handler, bounded to a small envelope head and 64 characters, and
the warning never includes parameter values. A rising counter calls for fixing
the caller's envelope order or extending the classifier, not increasing runner
capacity.

The SDK upgrade does not change motor's handler/HELLO_ACK signatures or bind
authorization. `on_hello_ack` still runs before frame reading starts, so storage
opening remains a background task and storage-dependent requests wait for it.
Unknown bind `call_mode` values are refused as `motor_call_mode_unsupported`;
known modes do not grant authority. Motor continues using the daemon's
principal and scope and does not advertise `call-modes/v1`. The SDK
now treats post-ACK resets as clean connection ends, including while that hook
is pending, and handler panics fail serving rather than silently losing replies.

Tests: `canonical_agent_and_direct_stream_envelopes_use_long_held_pool`,
`eighty_run_streams_leave_status_cancel_and_attach_responsive`, and
`same_route_stream_cancel_and_immediate_followup_do_not_cancel_jobs`.
Bind compatibility: `unknown_call_mode_is_refused_without_breaking_known_binds`.
Envelope and telemetry coverage:
`aft_method_envelopes_and_keyed_resubmits_use_long_held_pool`,
`keyed_aft_resubmits_keep_both_streams_in_long_held_pool`,
`reordered_stream_envelopes_increment_health_counter_and_warn_once`, and
`fallback_counter_counts_every_dispatch_but_warns_once_per_minute`.

## Configuration

The daemon manages `<config home>/cortexkit/motor.jsonc` and sends ck-motor the
complete settings. All keys are optional and user-wide. Invalid
changes are refused without replacing the current settings. If the daemon does
not advertise support for managed settings, ck-motor stays not ready and does
not read the file itself.

Before replacing the file by hand or from a script, check the candidate with
`ck-motor --check-settings FILE`. It runs the same schema and cross-field checks
ck-motor runs on settings the daemon sends, and prints `settings ok`, or the
reasons with exit status 1. A file
the daemon refuses leaves a restarted ck-motor waiting for settings. Test:
`check_file_accepts_managed_keys_and_refuses_a_left_over_key`.

| Key | Default | Applies | Meaning |
| --- | --- | --- | --- |
| `admit_direct_exec` | `false` | Live | Admit direct local callers (`ck motor run`) for their own jobs. |
| `direct_exec_max_timeout_secs` | `7200` | Live | Longest timeout a direct run may ask for. |
| `network_routing` | `true` | Live | Allow outbound internet access for Linux jobs. When off, requests for outbound access are refused and other jobs run offline. |
| `linux_jobs_online_by_default` | `true` | Live | Give outbound internet access to Linux jobs that do not specify a network mode. Has no effect while `network_routing` is off. See [Linux network access](#linux-network-access). |
| `cancel_other_checkout_requires_force` | `true` | Live | Ask for `--force` before cancelling a job that another checkout started. |
| `memory_sizes` | `true` | Live | Accept `memory_mib` requests for Linux, macOS and Windows. |
| `allow_named_ignored_files` | `false` | Live | Allow runs to send explicitly named Git-ignored files that pass [the snapshot rules](snapshot-contents.md#2-what-goes-in). |
| `worktree_roots` | `cortexkit/alfonso/worktrees` under the data home, or `[]` without a data home | Live | Absolute roots under which linked worktrees are recognised as task workspaces. |

The data home is the absolute `$XDG_DATA_HOME`, or `$HOME/.local/share` if
`$XDG_DATA_HOME` is unset, empty or relative (as required by the XDG
specification). With neither variable set to an absolute path, ck-motor has
no default worktree root and refuses to open its default storage, naming both
variables in the error. On Windows, without `XDG_DATA_HOME`, it is `%LOCALAPPDATA%`,
or `%APPDATA%` if only that holds CortexKit data, by the rule of the
`cortexkit-paths` crate that the daemon uses too.

Development launches may pass `--dev-config FILE`, a separate JSONC file with
`runner_instance` (default `main`), `broker_url` (default the production broker),
`broker_token_source` (default `ck_account`), and the test controls
`inject_tree_hash_mismatch` and `inject_snapshot_failure`.
The test controls and `broker_token_source: fake` are refused on instance
`main`. Production launches do not pass `--dev-config`. Operator commands use
the running module's launch configuration; `hosted-fence-probe` requires an
explicit broker URL and takes a `HOST/VM` placement argument.

A job's explicit `queue_wait_limit_s` always wins, for gate jobs (direct runs,
`--queue-wait`) too. Without one, the budget is 12 hours regardless of the
job's execution timeout. The execution timeout limits the command, not the
wait for it to start. The line goes by age, so a job that is refused and
submitted again starts at its end. The resolved budget is stored per job and reused after
restart. A gap between checks, including a restart, costs at most ten minutes
of waiting time ([scheduling.md](scheduling.md#queue-wait)). Tests: `ordinary_two_vcpu_linux_job_defaults_to_twelve_hours`,
`queue_budget_gate_uses_explicit_limit_else_twelve_hours`.

The module does not take runner endpoints in its settings; job placement comes
from the broker. For a Linux operator canary, see [placement hints](#placement-hints).

Source: `crates/motor-module/src/config.rs`.

### Linux network access

A caller can request outbound access (`--net`, or `network: "outbound"` in
`exec.run`) or opt out (`--offline`, or `network: "offline"` in `exec.run`). If
neither is requested, the settings decide.

| `network_routing` | `linux_jobs_online_by_default` | No explicit request | Requests outbound | Requests offline |
| --- | --- | --- | --- | --- |
| `true` | `true` | Outbound | Outbound | Offline |
| `true` | `false` | Offline | Outbound | Offline |
| `false` | `true` or `false` | Offline | Refused with `network_unsupported` | Offline |

The first row is the default and matches the safety levels Open and Balanced.
Careful and Locked use the second.

`ck-motor` resolves this once, before placement, and saves the result with the
job. The lease and the `run` frame of an online job both carry the network
request, whether the caller or the setting made it. For an offline job, the lease
has `net: false` and the frame has no `network`. The runner sees only the result;
see [job-isolation.md](job-isolation.md#6-network) for what it enforces.

Jobs with outbound access reach public IPv4 addresses only, can send any file
they can read to the internet, and never spill to a Boat overflow sandbox.
Offline commands have loopback and get `CARGO_NET_OFFLINE=true`. The server may
still fetch dependencies before the command starts. macOS and Windows jobs are
always offline; they accept an explicit offline request but refuse a request for
outbound access. Tests:
`linux_online_default_reaches_the_lease_and_run_on_both_routes`,
`fleet_network_keeps_the_opt_in_before_capture_or_contact`
(`crates/motor-module/src/motor/fleet_routing_tests.rs`).

### Requests a setting refuses

Three settings can stop a request. The refusal says what is off, names the
setting and says where to turn it on: on the Settings page or in `motor.jsonc`.
For the first two, `exec.run` returns the text as the terminal record's
`refusal_detail`, after the diagnostic code `hosted_request_rejected: `. For
`admit_direct_exec` it is the message of the refused bind, because no request is
read. `ck motor run` prints the text on stderr and exits 200. Callers may match on
the beginning of a text, so keep it when you change the rest. `network_routing`
refuses only explicit requests; other Linux jobs run offline while it is off:

| Setting that is off | Reason or code | The text begins with |
| --- | --- | --- |
| `memory_sizes` | `request_rejected` | `memory_mib requires exec-remote-memory/v1; memory_sizes is disabled` |
| `network_routing` | `network_unsupported` | `outbound network for remote jobs is not available yet; run without net` |
| `admit_direct_exec` | `motor_direct_refused` | `motor refuses direct binds` |

A route that was bound before `admit_direct_exec` was turned off gets
`motor_route_not_admitted` with the same advice. `ck motor list` works while the
setting is off: it opens its route with the harness name `ck-motor-list`, which
any local program may use. That route is bound, but serves only `hosted.list`;
everything else on it gets `motor_direct_refused` with the same text. A macOS or Windows job that asks
for network gets the `network_unsupported` text without a setting, because those
jobs never get network. Tests:
`a_terminal_shows_the_setting_and_where_to_turn_it_on`,
`memory_switch_refuses_explicit_sizes_before_any_contact`,
`direct_net_runs_still_require_network_routing`,
`direct_bind_is_refused_as_before_while_the_switch_is_off`,
`a_bound_terminal_route_is_told_which_setting_was_turned_off`,
`a_list_route_serves_the_list_and_nothing_else_while_the_switch_is_off`,
`the_list_works_while_direct_runs_are_off_and_other_commands_name_the_setting`,
`vm_network_refusal_names_no_setting_because_none_helps`.

## Who may call it

The daemon verifies each caller's identity; `ck-motor` authorizes each
operation separately. Binding to the module grants nothing by itself.

| Caller | Allowed operations |
| --- | --- |
| AFT, the agent tool (`reserved:aft`) | `exec.run`, `exec.attach`, `exec.cancel`, `exec.status`, `remote_builds.eligibility` |
| The CortexKit core (`reserved:prefrontal`) | None |
| A direct local caller, when `admit_direct_exec` is on | `remote_builds.eligibility`, `exec.run`, and `exec.attach`, `exec.cancel`, `exec.status` for jobs its route started or whose secret it holds; the operator checks `hosted.check` and `hosted.fence_probe`; `hosted.first` for any waiting job in the store; `hosted.find_job`, `hosted.list` and `hosted.cancel_any` for every job in the store |
| A direct local caller whose route uses the harness name `ck-motor-list`, when `admit_direct_exec` is off | `hosted.list` only |
| A direct connection the daemon verified as the CortexKit desktop app, when `admit_direct_exec` is off | `remote_builds.eligibility` only |
| Any other reserved principal, including the core's retired id `reserved:prefrontal-core`, and any other direct, unverified or absent principal | Nothing; refused by name |

Tests (`crates/motor-module/tests/it/placement.rs`): `aft_bind_is_admitted`,
`direct_bind_is_refused_by_name_even_when_harness_claims_aft`,
`unverified_and_absent_principals_are_refused`,
`reserved_aft_can_read_eligibility_but_reserved_core_cannot`,
`core_is_refused_exec_run`,
`remaining_cross_principal_and_unknown_operations_are_refused_before_params`,
`removed_runner_health_is_refused_like_an_unknown_operation`,
`other_reserved_principals_are_refused_at_bind`,
`retired_core_id_is_refused_at_bind`.

### Remote Builds eligibility

`remote_builds.eligibility` is a display-only status query with no parameters.
It reads the last in-memory sample from the five-minute account health probe,
which also checks promptly when the vault reports a different account. It does
not start jobs, reserve capacity, change settings, or check fleet capacity.
The reply contains `eligible` (`true`, `false` or `null`), `checked_at_ms` and
`valid_until_ms` (Unix milliseconds, 11 minutes apart), and `account_ref` (a
per-computer pseudonym, never the account ID; `null` when unavailable). A check
in progress for a new account returns no eligibility or account reference until
the new sample is ready. `eligible` is `null` without confirmation from a
successful tenant read for the current account, or after `valid_until_ms`.
Clients watching the catalog can re-read the query when the module publishes
an update; the update does not change the module's capabilities.

### Health

The daemon's `health.check` reads an in-memory snapshot; it never connects to a
runner or broker itself. The background sampler runs bounded job-status and
account probes. The account probe uses the same non-booking credential check as
`hosted.check`, without publishing token claims. Three failed account probes
or a stale sample degrade module health. Busy queues alone do not degrade it.
Failing detail starts with the reason, before the rest of the machine's report.

`health.check` returns an English `summary` and a matching `causes` entry when
something prevents a build from starting. Apps can translate the cause; older
readers keep the summary. Neither field is present in normal operation, even
when a job waits for capacity. A cause identifies the module's condition, not
whether any particular job started.

The summary is one sentence of at most 200 characters, with at most one
command at its end. Every state in which no build can start has one: not ready, first
check, checks that fail, signed out, locked vault, account service or broker out of
reach, account not enabled, Remote Builds too old, a clock that is behind, and
build history that is damaged or was written by a newer version. The sentence
never changes the status. Remote Builds reports `failing` while it waits for
settings or storage, and also when it is ready to answer but cannot read the
saved history. Failed or missing checks are `degraded`. An unattended upgrade
rolls back a module that was `ok` before the upgrade but isn't `ok` afterward.
The check knows a clock that is behind from the time
in the account's token, and doesn't notice one that is ahead. Test:
`every_state_without_builds_has_a_sentence_and_keeps_its_status`
(`crates/motor-module/src/health_cache_tests.rs`).

Module metrics contain `daemon`, `connection`, `platforms`, `machine`, plus the
local `request_pools` and `unreachable_refusals_since_boot` diagnostics in the
daemon's `HealthReport` envelope (`status`, `detail`, `metrics`). Job samples
show current waits, not historical queue percentiles. Tests:
`health_check_reads_only_cache_without_runner_calls`,
`busy_platform_is_healthy_without_host_telemetry`,
`idle_cache_stales_after_two_minutes_and_recovers`,
`unreachable_samples_and_three_failures_degrade_and_recover`.

For scoped `exec.run` requests, `ck-motor` stores the caller's session, scope
reference and epoch, and the optional `preset` with the job, for attribution
only. It never validates or chooses presets. Test:
`scoped_jobs_persist_session_preset_and_scope_without_preset_policy`.

## Authenticating to the runner

`ck-motor` uses the caller machine's CortexKit account bearer to ask the broker
for a lease. For HTTPS to the broker, the built-in certificate list decides first. The
computer's own list is asked only when nobody known has signed the certificate,
and never for the pinned TLS to `motor-host`
(test: `hosted::tests::broker_tls::computer_list_fallback_for_broker_https_and_pinned_host_rules`).
For registered hosts, `ck-motor` verifies the broker-provided TLS pin and proves
possession of the requester key bound to the lease.
`motor-host` verifies the signed lease before relaying to the runner. Eligible
Linux overflow jobs use the provider's SSH proxy with credentials from the
lease instead: `ck-motor` starts `ssh -W 127.0.0.1:<runner port>` and speaks to
the runner over ssh's own input and output. It accepts only the host key named
in the lease. The one-time key lies in a private folder in the system's temporary
folder and is removed with the connection. Tests:
`pinned_forward_echo_and_identity_cleanup_after_run_and_key_mismatch`,
`lease_identity_is_private_and_removed_on_drop_and_failure`.

`ssh` comes from the search path. On Windows, `ck-motor` then looks in
`%SystemRoot%\System32\OpenSSH` and beside Git for Windows. Without any `ssh`,
new jobs ask only for registered servers (`allow_spill: false`). A `--boat-only`
job is then refused before it starts with `hosted_connect_failed`, and the log
says `ssh could not be started`. Tests:
`programs_are_looked_for_in_absolute_folders_only`,
`windows_ssh_comes_from_the_search_path_then_windows_then_git`,
`a_missing_ssh_program_is_a_failed_connection_and_named_in_the_log`.

Connections to the broker and to registered hosts go through the proxy that
`cortexkit-tls` finds, and a dependency fetched with Git over HTTPS gets the same
proxy in `https_proxy`. Private and loopback addresses are always reached directly.
If the proxy fails, there is no direct attempt: the refusal ends with a sentence
about the proxy. `ssh` isn't given the proxy, so behind one new jobs ask only for
registered servers, as without `ssh`. Tests:
`connections_go_through_the_proxy_and_its_refusal_is_a_sentence`,
`no_proxy_for_everything_leaves_ssh_alone`.

### Retry hints on capacity refusals

A job the runner refuses because its queue wait ran out
(`refused_before_start`, reason `queue_wait_exceeded`) carries a
`retry_after_ms` hint when another job's completion is what frees it: enough
free permits, a running job's workspace, a queued job ahead in the same files,
or a job using this checkout as a sibling. The hint is the median queue wait of
the jobs the runner started in the last hour, clamped to 1000-60000 ms, and it
is absent when the job can never fit or when nothing started recently. The exact
rules are in [wire-protocol.md](wire-protocol.md#5-refusals-and-the-no-start-proof) (5.5 and
5.6). The runner computes the hint; `ck-motor` passes it through to the caller.

Tests: `capacity_refusal_carries_the_recent_median_queue_wait_as_its_retry_hint`,
`capacity_retry_hint_is_clamped_to_its_bounds`,
`impossible_demand_refusal_carries_no_retry_hint`,
`capacity_refusal_without_recent_starts_carries_no_retry_hint`,
`spill_withdrawal_carries_no_retry_hint`.

### A broker with newer rules

A ck-motor can be older than the broker's rules, for example on a computer that nobody
updates. Then a job is refused with `hosted_client_too_old` and the advice to run
`ck upgrade`, never with a sign-in failure. That covers three cases: the broker answers
426 `client_too_old` on any route, it answers with JSON of a form that ck-motor doesn't
know, or it grants a lease that breaks the rules that ck-motor knows, such as another
amount of memory. None of them is tried again. An answer that isn't JSON at all counts as
an unreachable broker as before.

Members of a lease reply that ck-motor doesn't know are ignored. Each name is logged once.

New lease and reattach requests can carry `client`, with the version of ck-motor and a
list of what it can do. It is switched off until the broker accepts it. A saved request is
always repeated byte for byte, so one without `client` never gets it. Tests:
`crates/motor-module/src/hosted/client_info.rs`,
`members_of_a_newer_broker_are_ignored_and_named_once`
(`crates/motor-module/src/hosted/placement.rs`) and
`crates/motor-lease/tests/it/client_info.rs`.

## Storage

The daemon delivers a SQLite storage descriptor, but `ck-motor` never opens
SQLite. It uses the descriptor's path to find a sibling directory
`<path>.ck-motor/`. Without a descriptor it uses
`$XDG_DATA_HOME/cortexkit/ck-motor/<runner_instance>`.

That directory holds an exclusively locked `lease` file, a compatible
`state.json` checkpoint (published atomically through `state.tmp`), checksummed
`journal-<epoch>-<sequence>.jsonl` segments, transient `spools/`, and the agent's
runtime directories.

At startup, ck-motor writes `engram-catalog.json` in its data directory. The
`motor/storage` entry marks the store as device-local, so it isn't backed up: a
restored copy would hold stale jobs, runner bindings and pending cancels, and
could replay a cancel. The catalog contains no settings. Engram backs up the
CortexKit settings folder separately. The release manifest tells the restore
service to keep the destination computer's `worktree_roots` because those
paths name folders on that computer.

The key used to hash hosted workspace and repository identities lives in ck-motor’s
private space in the credential vault. Losing the key only makes each checkout’s
next hosted job start in a fresh workspace instead of reusing its previous hosted
workspace. If the vault is unavailable, hosted jobs are refused as never started.

### The first 30 seconds after a start

After every start the vault answers ck-motor with `not_found` until the daemon
has recognised it as a first-party module, which takes a second or two, and up to
about 20 seconds until everything is back. For 30 seconds after its start,
ck-motor therefore treats a `not_found` as "not ready yet" and asks again on a new
connection, after 1, 2, 4 and then every 8 seconds. This covers the account token
and the placement key, for new and resumed jobs, reattaching, settling a job, the
account health check and eligibility. New and resumed jobs wait within their
queue-wait budget and can be cancelled meanwhile. After the 30 seconds, or once
the vault has handed out a token, a refused token is final. The placement key has
its own connection, so it keeps its 30 seconds until it has been read once. An
account that isn't signed in is reported at once. The vault checks the program's
permission before checking sign-in. A final `not_found` reports missing permission
(`hosted_account_not_found`), not a signed-out user. Only `auth_required` asks
the user to sign in. Tests:
`identity_change_keeps_the_reason_the_account_disappeared`,
`every_state_without_builds_has_a_sentence_and_keeps_its_status`,
`a_run_waits_until_the_vault_recognises_the_module`,
`a_run_is_refused_when_the_vault_still_refuses_after_the_window`,
`a_resumed_job_waits_until_the_vault_recognises_the_module`,
`a_reattach_waits_until_the_vault_recognises_the_module`,
`a_starting_module_answers_with_the_real_account_once_the_vault_recognises_it`,
`a_vault_that_never_recognises_the_module_gives_the_refusal_after_the_window`,
`a_refused_connection_is_replaced_before_the_next_request`.

Jobs that need an account token at the same moment share one request to the vault,
whether it brings a token or fails for the moment. The failure isn't kept: whoever
asks later asks the vault again. Test:
`account_token_waiting_callers_share_one_transient_failure`.

With the journal backend, each synchronous mutation appends the complete changed
records and deleted keys
as one SHA-256-checked transaction and fsyncs it before returning. Cancellation,
Run bindings, resubmission bindings, pending broker finishes, and direct-secret
creation are not deferred. A new job is stored with its key, route, return paths and
request in one transaction, before its work starts. Test:
`a_new_job_is_stored_complete_and_once_before_its_work_starts`.
Legacy fallback synchronously writes JSON snapshots;
no background worker writes the store then. Test:
`only_changes_write_the_store_while_it_has_no_journal`.
A partial or checksum-invalid final journal frame is
ignored and truncated before the next append; interior corruption or sequence
gaps fail startup rather than silently dropping durable intents. If `state.json`
is missing but journal segments with records are there, the records can't be
replayed. `ck-motor` then moves those segments into a folder beside the store,
named `<store>.kept-<UTC time>`, logs a warning and begins a new store. It never
deletes that folder, and `ck doctor` reports it for as long as it exists. An empty
segment without `state.json` comes from a first start that failed and is removed.
Tests:
`a_start_without_the_checkpoint_keeps_the_journal_and_begins_a_new_store`,
`a_store_without_its_main_file_is_a_problem_before_and_after_the_next_start`,
`journal_replays_atomic_upserts_and_deletions_without_shutdown`,
`torn_final_frames_are_truncated_before_later_appends`,
`corrupt_interior_frames_and_sequence_gaps_are_errors`.

A background worker rotates the journal and publishes a checkpoint after 1 MiB
or when a non-empty journal's checkpoint reaches five minutes. It retains covered
segments until the checkpoint rename and directory sync succeed. At 8 MiB
(plus at most one transaction) writers wait for compaction, or fail before their
effect if compaction failed. Failures are logged; the five-minute freshness bound
cannot be guaranteed while checkpointing is failing. Tests:
`checkpoint_rotation_publication_and_cleanup_keep_the_suffix`,
`checkpoint_age_triggers_at_five_minutes_even_below_byte_threshold`,
`hard_budget_rejects_effects_when_background_compaction_fails`.

Opening a metadata-free legacy JSON store migrates it once under the same lease.
Migration failure logs a warning and leaves the synchronous JSON writer usable;
errors replaying an already-active journal do not fall back to a stale checkpoint.
The initial implementation still clones and compares the in-memory state; the
record-sized improvement is in disk writes, not CPU complexity. The test
`lifecycle_writes_record_sized_bytes_with_8000_retained_jobs` measures actual file
payload bytes for the same eight-transition hosted lifecycle with 8,000 retained
jobs and 547 snapshots, reporting compaction bytes separately.

The effective checkpoint plus journal holds:

- `jobs`, keyed by job ID: the queue-wait limit, any pending cancellation, the
  terminal record when `ck-motor` itself ended the job (for example a refusal
  before upload), optional attribution (session, preset, scope), and an optional
  `direct_secret_hash` (SHA-256 of a direct job's secret, never the secret itself);
- `snapshots`, keyed by workspace: the commits the runner has accepted, used to
  send only missing history next time.

`ck-motor` appends one JSON line per finished job to
`history/jobs-YYYY-MM-DD.jsonl` under the store, using the UTC finish date.
History files older than 30 days are removed at startup and once a day. Each
line records `job_id`, UTC RFC 3339 `finished_at`, `caller` (module ID or
`direct`), `project` (repository folder name), `platform`, `place` (host and VM
as `host/vm`, `boat/machine-id`, or a configured runner name), `vcpus`,
`memory_mib`, `network`, `queued_ms`, `run_ms`, `total_ms`, and `outcome`
(`type` and any `code` or `reason`). Unknown fields are omitted. Pending
sidecars in `history/pending/` hold only the job
metadata needed to write history after a restart. History and its sidecars
contain job IDs and project folder names, but no commands, output, environment
values, or paths beyond the repository folder name. A history write failure
does not change the job result.

The legacy record fields remain compatible. The optional `_journal` checkpoint
metadata identifies format version 1, epoch, sequence and checkpoint time; old
readers ignore it. Absent attribution loads as none. Test:
`older_state_loads_without_attribution_and_keeps_cancel_intent`.

### SUBC rollback procedure

SUBC normally sends SIGTERM, waits for ck-motor to exit, and only then places the
previous binary. SIGTERM, GOODBYE/EOF and orderly shutdown freeze durable
mutations, join compaction and publish a current compatible `state.json` **before
releasing the storage lease**. Export failures are logged as errors: do not
proceed with rollback on such an error.

After a crash, or if shutdown export failed, use the **new, journal-aware binary**
while the daemon is stopped:

```sh
ck-motor store-checkpoint --root /path/to/store.db.ck-motor
```

This offline command acquires the same exclusive lease, replays the journal,
exports current compatible JSON and exits non-zero on any export/replay/lease
failure. The root must contain an existing `state.json` checkpoint. If the
checkpoint is missing, the command refuses to export and leaves any journal
files untouched. Only replace the binary after exit status 0. Do not delete
journal files or copy state.json by hand. A ck-motor build from before the
journal existed cannot replay one, which is why the export must come first.
An abrupt stop followed by rollback **without** this command may lose up to five
minutes of transitions, including cancellation and Run intent fences (longer if
checkpointing was failing). A clean stop is lossless only if its checkpoint
export succeeds: check shutdown logs for export errors rather than treating exit
alone as proof. After a crash or failed export, require the offline command's
exit status 0.
On re-upgrade, metadata removed by an old writer makes its JSON authoritative;
stale journal epochs are not replayed over that writer's changes.

`python3 scripts/mixed-version.py` retains the oldest-client wire lane and builds
the unchanged `222d833` module for rollback. Tests
`rollback_clean_shutdown_exports_every_transition_for_222d833` and
`rollback_offline_checkpoint_exports_crash_suffix_for_222d833` compare all job fields except the renewed `retain_until_ms` through an actual old
reader/writer, including `pending_cancel`, `run_sent`,
secret hashes, pending finishes and snapshots. The offline command's
lease and failure behavior is covered by
`offline_checkpoint_takes_the_lease_and_fails_closed_on_export_error`.

The optional direct-secret hash defaults to absent and is omitted for other
jobs. It expires with the retained job record, not when a route disconnects.
The ck-motor `state.json` reader at revision `7274b0b` ignores the new hash
field and can load a store written by this version;
if that older module rewrites the store, it drops the hash, so upgrading again
does not recover reattachment to those jobs. Tests:
`direct_secret_hash_survives_reopen_and_expires_with_its_job`,
`direct_secret_reattaches_replays_and_never_leaks`.

On shutdown `ck-motor` exports its storage checkpoint.

## Caller submission keys

ck-motor advertises `exec-remote-submission-key/v1` and implements the caller
contract in `cortexkit-exec-remote-types` 0.2.14. A caller must check this
capability before sending `submission_key` or `resume_from_seq`: older executors
ignore those fields and could start the command twice.

An attested module caller may send an opaque `submission_key` of 16 to 128
printable ASCII bytes (`0x21` through `0x7e`, no whitespace). Invalid keys and a
`resume_from_seq` without a key are `invalid_params`, naming the offending field.
Keys are scoped to the daemon-attested module principal, never to a route,
session or connection. The principal/key, request digest and logical job ID live
in the job's durable journal record before any runner submission, including
hosted and Boat submissions. They expire together with the job, no earlier than
the job's 24-hour retention horizon. An unknown or expired key starts a fresh
submission; forgetting a key is not proof that an old request never ran.
A rollback to a ck-motor that predates keys rewrites its store without the key
records, so after rolling forward again, a key recorded before the rollback is
unknown and a resubmit with it starts a fresh job. The older ck-motor doesn't
advertise the capability, so callers send no keys while it runs.

Resubmitting the same request with a known key attaches to its existing logical
job and sends `Accepted` with `attached: true` and the existing job ID. A fresh
admission omits `attached`. An absent replay cursor starts at the beginning;
`resume_from_seq` is exclusive, unlike the inclusive `exec.attach.from_seq`.
Returned-byte expiration and outcome-unknown rules remain those of ordinary
attach. Resubmissions retain their key and caller-visible job ID, even when
the stored runner-side ID differs.

The SHA-256 digest uses RFC 8785 canonical JSON of the caller request, before
snapshotting or converting return paths, with the key and replay cursor removed
and disallowed environment entries filtered out. It covers command, cwd,
workspace and repository paths, siblings, platform, weight hint, network,
timeout, queue-wait limit, forwarded environment and return options. JSON field
order and a newly captured checkout do not change the request. A changed request
is refused with `request_rejected` and detail `submission_key_mismatch`.

A recorded submission that provably never reached runner admission returns the
final refusal `submission_never_accepted`; the caller can choose a new key.
After a Run attempt, ck-motor uses the existing attach machinery to recover
runner records, not another Run. A missing recent build-server job is fenced by
the runner's durable attach tombstone. An unavailable runner is not evidence
that nothing ran. Every keyed refusal has its own job ID, never the earlier
job's; a mismatch does not alter the earlier job.

Only attested module principals can use keys today. subc's `Principal::Direct`
has no stable caller identity, and its bind identity is caller-supplied. A keyed
direct `exec.run` is refused before recording a key, as `request_rejected` with
detail `submission_key_requires_attested_caller`. `ck motor run` continues to
use its existing per-job secret files for reattach. Direct submission keys need
subc to attest a stable direct caller identity across reconnects; neither a
route handle nor a claimed session name can supply that boundary.

AFT heads and workers share `reserved:aft`. A head that knows a worker's key and
original request can therefore resume its detached job, as it can attach by a
known job ID. There is no new job enumeration or head/worker delegation API.

Source: `src/motor/submission_key.rs` and `src/storage.rs` under
`crates/motor-module`. Rules are covered by `known_key_replays_exclusively_and_does_not_recapture_checkout`,
`digest_is_canonical_and_covers_all_caller_execution_fields`,
`digest_mismatch_refuses_under_its_own_id_without_changing_job`,
`two_principals_have_separate_namespaces_and_stream_authority`,
`durability_before_runner_submission`,
`restart_between_key_record_and_submit_is_final_never_accepted`,
`restart_after_run_with_lost_ack_reattaches_runner_record`,
`run_fence_without_runner_admission_uses_attach_tombstone`,
`refused_key_survives_restart_and_different_request_still_mismatches`,
`runner_acceptance_is_remembered_before_network_echo_refusal`,
`concurrent_resubmits_start_one_job`,
`unknown_key_with_cursor_starts_a_fresh_submission`,
`keyed_spill_return_keeps_one_logical_job_across_restart`,
`keyed_hosted_route_reattaches_without_second_run`,
`submission_key_retention_matches_job_and_expired_key_is_unknown`,
`direct_submission_key_requires_an_attested_caller`,
`malformed_submission_fields_are_invalid_params_on_both_routes` and
`aft_head_route_can_resume_worker_submission_after_route_rebind`.

## Agent runs: hosted usage and returned files

These additions to AFT's `exec.run`, `exec.attach` and `exec.status` follow
`cortexkit-exec-remote-types` 0.2.14. Source: `crates/motor-module/src/agent_route.rs`.

**Hosted usage.** A job whose Run frame went to a hosted runner (first-party or
Boat) has `hosted` on its terminal record. It holds `placement` (the lease's host,
or `first_party` for macOS and Windows) and `billed_vcpu_ms` once billing has
settled. Jobs without a hosted lease omit `hosted`.
ck-motor adds no wait for billing. The job stream
already holds a first-party hosted terminal up to five seconds for the host's
settlement record, and settles a Boat job with the broker before sending its
terminal record. If billing is still pending after that, `billed_vcpu_ms` is
absent. A
later `exec.attach` re-sends the terminal record and `exec.status` returns it,
both with the figure as it stands at that moment.

**Output of a Boat job.** The machine holds the only copy, and settling releases
it. If no caller is attached when the job ends, for example because ck-motor or
the caller has just restarted, ck-motor keeps the machine for up to a minute so
the caller can attach again and read the output. A cancelled job is settled at
once. A later attach that asks for output gets `history_expired`; `exec.status`
still returns the real result. Tests:
`boat_finish_keeps_the_output_for_a_caller_that_lost_its_connection`,
`boat_finish_waits_at_most_a_minute_for_an_absent_caller`.

**A server that refuses an attach.** `auth` in reply to an attach means that the
server has no record of the job any more, but also that it can't check a token yet
after its start, that its clock is wrong, or that it still has the job's last
connection. So ck-motor gives a job's result up only after at least three such
refusals, each at least a quarter of an hour after the one before and all of them
over at least an hour. Only refusals after the job's time limit plus ten minutes
count, or after its end if that is known. Until then ck-motor asks again and again,
`exec.status` has `result not fetched yet: ...` in `waiting_on`, and `ck motor run`
and `attach` print the same line. Fetching the output of a finished job again
follows the same rule: `history_expired` comes only after that hour. Before it, and
when the server has no room, the attach tries again for up to ten minutes and then
ends with `motor_output_unavailable`. The count is in memory, so a restart of
ck-motor begins it again. Tests:
`only_refusals_over_an_hour_are_final`,
`hosted_auth_health_and_status_share_one_recovery_until_an_hour_of_refusals`,
`hosted_finished_replay_outlasts_a_server_that_refuses_connections`.

**Job memory.** With `memory_sizes` on, the default, ck-motor lists
`exec-remote-memory/v1` and accepts `memory_mib` for Linux, macOS and Windows.
With the switch off, an explicit size is refused before start. Linux sizes are
in whole GiB (multiples of 1024 MiB), up to 262,144 MiB, and are forwarded to the
broker. For registered
Linux hosts, the default is 1.5 GiB per vCPU rounded up to a whole GiB, at least
4 GiB but no more than 2 GiB per vCPU, then clamped to the host's per-job memory
ceiling. The broker uses that default for an omitted or smaller size and
refuses a size no eligible host can fit.

macOS and Windows jobs get a whole VM. The memory request selects a host;
it does not resize the VM or limit how much of its memory the job can use.

| Platform | vCPUs in the lease | Memory in the lease |
| --- | --- | --- |
| macOS | 4, the VM's fixed size, for any request | 6144 MiB when omitted or at most 6144 MiB |
| Windows | 4 for any request, even if the VM has more processors | The stated minimum rounded up to whole GiB, at least 8192 MiB (also when omitted) and at most 16384 MiB |

The client refuses requests above those limits before upload. A Windows request
within the range can still exceed every registered host's limit. In that case
the broker returns `no_host_fits` rather than making the job wait for a smaller
VM. A suitable host that is busy is a reason to wait. The Run frame's
`weight_hint` matches the lease's 4 vCPUs. See [Windows jobs](windows-jobs.md).

The per-job Linux VM caps the job's whole memory cgroup at the broker-signed
memory plus any signed burst. Reclaimable file cache is reclaimed before a
process is killed, so size the job by its working set: heap, shared memory and
kernel memory. Job results report the highest sample as `memory_peak_working_mib`
and the reservation **without** burst as `memory_stated_mib`, when available.
This applies even when the server stops the job under memory pressure.
A job killed at its own limit reports
`oom_kill` with `cause: job_limit`, so the caller knows to state a larger size.
Memory fields are preserved on delivery, status and attach; unknown values are
omitted. See [job-isolation.md](job-isolation.md#7-limits) for the limits on other
runners and the fallback when host memory metadata is absent.

When a Linux runner sees a job spend at least 60 seconds and at least 20% of its
runtime waiting for memory, it adds a `runner:` note to stderr before the
terminal result, even if the command succeeds. The note recommends asking for
more memory or running less work at once, without guessing a size. It does not
change the job outcome and is not added to out-of-memory advice. When the
runner retains a terminal evidence detail, `memory[stall_ms=…]` records the
cgroup's last available memory stall total; `unavailable` means no sample was
read.

When a Linux job ends after the runner observes fewer than 64 MiB free or fewer
than 256 free inodes in its checkout or build volume, it can add a `runner:` note
to stderr naming the disk space or file count limit. The note suggests cleaning
`target/` or building fewer targets at once, and is omitted when output storage
is full or the job was stopped by an out-of-memory kill.

The terminal record can report a full disk even when the runner cannot save
the stderr note. A full disk can also prevent the command from writing its own
files. See [output recovery](wire-protocol.md#7-attach-replay-and-reattach).

**Returned files.** `return_paths` names files relative to the request's `cwd`;
`return_max_bytes` caps their total size, 262,144 bytes when absent. A larger
cap is refused as `invalid_params` before any job exists, whether or not paths
accompany it. Each path is joined to `cwd` and its `.` and `..` components are
resolved, so a path may climb out of `cwd` to another part of the workspace;
then the same lexical bounds as direct runs apply before start: an absolute
path, more than 64 paths or a path outside the workspace is refused as
`request_rejected` with `return_paths_exceeded`. Hosted runners collect files in
the same way as the build server. The runner's result reaches the caller as a
`return_result` record immediately before the terminal record, with paths
relative to `cwd` (climbing with `..` where a file lies outside it). Collection
failures (`over_cap`, `missing`, `escape`, `not_regular`, `frame_limit`) do not
change the job's outcome. A reattach from before the record's `seq` replays it.
Files are also collected after the job's processes are killed when it is
cancelled or reaches its time limit (tests:
`return_paths_collects_file_after_cancel`,
`return_paths_collects_file_after_timeout`,
`return_chunked_collects_file_after_cancel`, and
`return_chunked_collects_file_after_timeout`).

On Windows, `workspace_changes` is a separate list of names. To receive a
file's contents, name it in `return_paths`.

The names of returned files come only from the job's own request, never from the
server's list: a server or a job's machine can be taken over, and the names lead into the
checkout. `ck-motor` keeps the requested paths with every job. It gives the files these
names in order, and drops what goes beyond the request, with one log line. The first record
of a direct stream has the list as `return_paths`, also when it is empty, and the command
line takes names from nowhere else. If an older ck-motor sends no list, `ck motor attach`
writes no file and says so. Tests: `a_servers_list_never_adds_or_names_a_file`
(`crates/motor-module/src/motor/asked_files.rs`) and
`an_attach_creates_no_file_that_only_the_server_names`
(`crates/motor-module/src/cli/return_tests.rs`).

Only a request with non-empty `return_paths` receives the record. This route
has no per-caller capability handshake: `started` goes to every caller, and
older callers skip it as an unknown record. ck-motor instead lists `exec-remote-return/v1` among
its capabilities, and a caller sends paths only to a module that lists it.
Callers built before 0.2.9 cannot send the field, so they never receive the
record.

The record reports returned paths in caller spelling: a `/home/...` request
gets `/home/...` back, on delivery, on attach and on replay, from a runner that
stores the checkout elsewhere
([job-isolation.md](job-isolation.md#38-caller-root-mapping)).

**Chunked returned files.** A request that also sets `return_chunked` defaults
to 10 MiB of files (64 paths at most) instead of 256 KiB. `return_max_bytes`
then defaults to 10,485,760. Callers may request up to 128 MiB (134,217,728 bytes) on Linux,
Windows and macOS when the runner chosen for the job advertises it. Above
262,144 bytes, `return_max_bytes` is allowed only with `return_chunked`.
Instead of `return_result`, the stream
carries `return_chunk` records (at most 512 KiB of one file each, all of one
file's chunks before the next file's, in request order) and then one
`return_manifest` immediately before the terminal record. The manifest lists
every requested path exactly as the caller sent it, with its size and SHA-256,
or a failure: `missing`, `not_regular`, `escape`, `over_cap` (with the file's
size; it would have passed the cap, which the runner decides before reading any
file, so it has no chunks) or `read_error` (the file changed size, or its path
named a different file, while it was read; its bytes are not sent). Paths are
collected through the same no-follow walk as `return_result`.

The runner keeps returned bytes for one hour after the job ends, in their own
directory beside the job record, written and synced before the record that
names them, like replayed output. Within that hour a reattach replays the same
chunks and manifest at the same seqs. After it, a replay sends no chunks and
the manifest at its original seq, with each returned entry turned into
`expired` (keeping its size) and `total_bytes` 0. That leaves a seq gap just
before the manifest; callers that set `return_chunked` accept it. The job
record itself still lives for the usual 24 hours.

All jobs of one ck-motor share a budget for packing their uploads: two Git commands
that pack objects run at once, and the next job waits for its turn. Commands that
only look something up don't count, so a job whose server has everything already
never waits. The wait comes after the job got its server and shows no progress of
its own. A cancel ends the wait and the job as cancelled. If ck-motor stops, the
job stays saved and goes on after the restart. The server takes a job only for five minutes after the
lease; two minutes before that, a job starts to pack without its turn. If packing
itself takes longer than that, as for the first upload of a very large repository,
the job gives the booking back and asks for another under the same queue key. The
packed files are kept, and a server that needs the same ones gets them at once.
This happens at most three times. Tests:
`a_job_that_packs_for_longer_than_its_server_waits_gets_another_booking`,
`two_jobs_pack_at_once_and_the_others_wait_for_their_turn`,
`a_job_whose_server_would_not_wait_longer_packs_without_a_turn`,
`a_job_waits_for_its_turn_to_pack_and_a_cancel_ends_the_wait`,
`a_cancel_ends_a_direct_job_that_waits_to_pack_as_cancelled`,
`a_stop_stores_no_result_for_a_direct_job_that_waits_to_pack`,
`a_job_that_waited_to_pack_runs_after_a_restart`.

When ck-motor starts and a job has ended meanwhile, it fetches only the job's result
from the server. The output and the files returned in pieces stay there until a
caller attaches. A file record of an older server, which ck-motor has to store, and
the files of an overflow machine, which ends with its job, are still fetched at once.
Test: `hosted_restart_leaves_returned_files_on_the_server_until_someone_asks`.

The runner's `--return-budget-bytes` disk budget covers chunked returned files
only, including reservation overhead. A job whose returned files need disk
budget waits in the queue for it and is never cut down to a smaller limit.
The reservation covers the requested limit in up to 64 files, each of which
starts a chunk of its own, so a finished return never needs more than was
reserved. The runner refuses to start with a budget that doesn't cover one
reservation at the maximum it advertises, whether that is the default 10 MiB or
`--return-chunked-max-bytes`.
While collection is in progress, the job keeps its requested reservation. When
collection finishes, the reservation shrinks to the committed chunk bytes plus
filesystem overhead for those chunks, and stays reserved until the chunks are
deleted, an hour after the job ends. Legacy `return_result` data keeps its
existing 256 KiB cap and job-history retention.

ck-motor lists `exec-remote-return/v2` next to v1, and a caller sets
`return_chunked` only for a module that lists it. The runner advertises
support with `return_chunked` in its Hello and its ceiling with
`return_chunked_max_bytes` (absent means 10 MiB). ck-motor also lists
`exec-remote-return/v3`. If the runner chosen for the job
advertises a smaller ceiling than requested, the job is refused before Run,
never reduced to a smaller limit. A runner without chunked support gets no
Run: the job is refused before start as
`request_rejected` with `return_chunked_unsupported`. Callers that do not set
the flag get exactly the `return_result` behaviour above.

Tests: `agent_route::tests` in `crates/motor-module/src/agent_route_tests.rs`
(hosted usage, settled and pending billing, a hosted return result, the chunked
cap and path echo), `crates/motor-module/tests/it/return_paths.rs`
(`return_chunked_agent_caller_gets_a_verified_430_kb_file`,
`return_paths_agent_v1_caller_gets_only_return_result`,
`return_chunked_runner_without_capability_refuses_before_run`),
`crates/motor-runner/src/tests/return_paths.rs`
(`return_chunked_430_kb_file_round_trips_through_replay_and_restart`,
`return_chunked_replay_after_one_hour_skips_chunks_and_leaves_a_seq_gap`),
`crates/motor-runner/src/return_paths.rs` (the 10 MiB cap, growth and a file
swapped for a symlink), and in
`crates/motor-module/tests/it/operator_cli.rs`
`agent_return_paths_send_return_result_immediately_before_the_terminal`,
`agent_without_return_paths_never_receives_a_return_result`,
`agent_over_cap_return_max_bytes_is_invalid_params_and_never_runs`.

## Direct runs

`--json` may go before or after a command name. `hosted-check` and
`hosted-fence-probe` already print JSON, as do `ck-motor --manifest`, its
legacy spelling `--print-manifest` and `ck-motor --causes`; `--json` leaves
that output unchanged. `ck-motor --causes` lists the facts that apps can
translate. It needs no running service, settings or job store. The same bytes
ship as `causes-motor.json` beside the release archives.
Other commands refuse `--json` by name. Use `ck motor attach JOB_ID --status`
for JSON job status. Words after `ck motor run --` go to the job, including
`--help`, `-h`, or `--json`.

`ck motor run [--platform linux|macos|windows] [--vcpus N] [--memory N] [--sibling PATH]... [--env NAME=VALUE]... [--timeout SECONDS] [--cwd PATH] [--secret-file PATH] [--hosted | --boat-only] -- COMMAND...`
runs one command on the runner from a script with no agent behind it, streams
its output, and exits with its status. It works only when `admit_direct_exec`
is `true` in the configuration file ([Configuration](#configuration)). Linux
is the default; `--platform macos` and `--platform windows` select the
corresponding broker platform.

When ck-motor has copied the files, `ck motor run` prints one line on stderr:
`files copied; you can edit or remove this folder` in a linked worktree, and
`files copied; you can edit this folder` in a main checkout. With
`--return-path` it says only that you can edit the folder, because the returned
files are written into it at the end.

While a hosted Linux job waits for a lease, `ck motor run` reports `queued: waiting
for a free Linux server` on stderr, with the broker's reason when available.
Hosted Linux jobs from one checkout run on up to four server-side copies of the
checkout. When all four are busy, `ck motor run` says
`waiting for an earlier job on this checkout` while waiting for a checkout copy,
and `ck motor attach --status` shows the same wait in `waiting_on`. A Windows
or macOS runner serializes jobs using the same checkout.

The first booking request asks for an immediate reply. After a `503 no_capacity`
without a `reason`, an unpinned job with at least 90 seconds of queue time left
can ask the broker to keep the next request open for up to 80 seconds. The
broker can reply sooner. The client follows `Retry-After` either way. After a
lost reply it asks again without the wait, using the same booking. If an older
broker rejects the wait field, subsequent requests omit it. Tests:
`only_plain_capacity_followups_can_wait_and_never_beyond_the_budget`,
`lost_held_reply_retries_the_same_booking_with_a_short_request`,
`a_broker_that_does_not_know_wait_gets_short_requests_for_the_rest_of_the_run`.

A waiting job isn't tied to one copy. After each `no_capacity` it checks whether
fewer jobs hold another copy than its own, and if so asks for that one. That
request is a new booking under the same `queue_key`, so the job keeps its place
in the line. The wait field does not change the booking. If the broker calls the copy busy
three times in a row, the job counts it as held even when no local record shows
who holds it. A restart chooses the copy again too. Tests:
`a_fifth_build_takes_the_copy_that_becomes_free_first`,
`a_copy_that_stays_in_use_is_left_after_three_answers`,
`a_build_resumed_after_a_restart_takes_a_free_copy`.

If a registered server refuses a waiting job for maintenance (`runner_draining`)
before acceptance, ck-motor requests a new booking under the same `queue_key`.
The job keeps its ID, captured files and remaining wait time. The refusal must
identify that exact request. This rule does not apply to a job already accepted,
a lost reply, a request with no wait time left, an operator probe or a job on
a rented Boat sandbox. Tests: `registered_runner_draining_rebooks_with_original_queue_and_capture`,
`draining_without_matching_admission_proof_is_not_rebooked` and
`runner_draining_does_not_restart_the_budget`.

`ck motor first` works for Linux, macOS and Windows builds, each within its
platform's line (test: `macos_and_windows_builds_go_first_too`).
While the broker keeps room for a build put first that way, the
project's other builds wait as for any lack of capacity, and the wait reads
`another build of this project goes first: ` with the start of that job's ID.
After two minutes, a build that the broker says could go first itself
(`can_go_first` in its `no_capacity` answer) gets the matching command in
status and in one placement progress record. Both apply on every platform. Tests:
`a_build_that_waits_behind_the_project_first_one_says_so_within_its_queue_budget`,
`going_first_is_offered_once_after_two_minutes_while_the_broker_allows_it`,
`native_waits_name_the_projects_first_build_and_offer_to_go_first`.

For macOS and Windows lease waits, placement progress and status also say how
many builds the broker places first, and until when at the latest the servers are
reserved if every suitable one is:
`waiting for a free macOS server (the broker has no free capacity); 5 builds
ahead; the server is reserved, until 05:40 UTC at the latest`. With no build
ahead it reads `next in line`, and from 64 on `64 or more builds ahead`. The
time comes with its date when it isn't today (UTC). A reservation usually ends
sooner, so the time is not an appointment, and one already past is left out. A
wait without a time doesn't mean that no server is reserved: the job may still
be able to start before the reservation does. The text always follows the usual
wait, changes only when the broker's answer does, and goes away once an answer
carries no `queue`. A progress record is limited to 120 bytes, so a long one
leaves out `the server is`, and the longest says `reserved, ends by` and the
time. `jobs_ahead` stays absent during this wait, because it counts jobs at a
runner. Tests:
`the_queue_hint_names_builds_ahead_and_the_end_of_a_reservation`,
`a_missing_or_malformed_queue_gives_no_hint`,
`the_longest_queue_hint_is_shortened_to_fit_a_progress_record`,
`native_waits_name_the_brokers_queue_until_an_answer_leaves_it_out`.

For Linux lease waits, placement progress, status and a queue-expiry refusal can
suggest a shorter time limit, fewer vCPUs, less memory, or no outbound network.
These changes can help a job start sooner, but do not guarantee it. The broker
decides the time limit for overflow; a repeated lease keeps the spill setting it
first sent. A gate job can opt in with `ck motor run --allow-spill` without giving
up gate priority. Use `--offline` with `--allow-spill` if Linux jobs are online
by default. The advice to use `--allow-spill` or to do without network access
appears only while the broker's refusal says `"overflow_open": true`, that is,
while overflow machines take builds. Only `ck motor run` names its flag. Tests:
`fleet_overflow_limits_reach_status_progress_and_queue_expiry`,
`stored_allow_spill_presence_and_value_survive_lease_re_requests`,
`cloud_overflow_workspace_busy_and_malformed_limits_are_advisory`.

`--return-path PATH` writes a file returned by the job back to the local
checkout. Returned files from Linux and macOS keep their executable bit.
When the runner reports the bit, `ck motor run` creates executable files with
mode `0777` and non-executable files with mode `0666`, both subject to the local
umask. Paths with a `.git` component (`.git` in any letter case) stay
non-executable when the bit is reported. A runner that doesn't report the bit
(Windows, or an older runner) leaves files as before. On macOS, files returned
from the build folder (`target/`) don't report the bit yet and are left as
before.

A returned file never replaces a local file that changed since the job was
submitted, or that was created since then: the local file stays, and the returned
one is written beside it as `NAME.returned-` and the last 8 characters of the job
ID, with one line on stderr. A copy that was edited since stays as well; the next
one is named `NAME.returned-ID-2`, and so on up to 20. `ck motor run` compares the
contents (SHA-256), also when the size and the modification time are the same as
before. `ck motor attach` has nothing to compare with and treats every local file
with other contents as changed. A local file that already has the returned
contents is left alone, unless the job changed its executable bit. Tests: `cli_return_keeps_a_file_that_changed_while_the_job_ran`,
`cli_return_keeps_a_replaced_file_with_the_old_size_and_time`,
`cli_return_on_attach_replaces_no_file_that_was_edited`,
`cli_return_of_two_jobs_from_the_same_minute_keeps_both_files`,
`cli_return_of_a_file_that_became_executable_sets_the_bit`
(`crates/motor-module/src/cli/return_tests.rs`).

`--memory N`: Refused if `memory_sizes` is off. On Linux, it requests a memory
reservation in GiB. The server may allow the job to use extra memory above that
reservation. On macOS and Windows, it requests a minimum VM size in GiB; the lease
uses the corresponding size from the table above. Without the flag, the
platform's default applies.

`--queue-wait N`: seconds the job may wait for a runner before it is refused (default 43200).

`--env NAME=VALUE` sets a build variable explicitly; nothing is inherited from
the local shell. A name outside the [forwarded-variable rules](job-isolation.md#5-environment-from-the-caller)
refuses the run before submission or upload (exit 200), rather than silently
ignoring the override. Set such a variable inside the command instead.
`RUSTUP_TOOLCHAIN` is forwarded to select an installed Rust toolchain; no other
`RUSTUP_*` name is forwarded. Names containing `TOKEN`, `SECRET`, `PASSWORD`,
`KEY` or `CREDENTIAL` remain refused.

`--env` refuses names controlled by the Linux runner: `HOME`, `CARGO_HOME`,
`RUSTUP_HOME`, `CARGO_NET_OFFLINE`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`,
`TMP`, `TEMP`, and `PATH`. Linux jobs without network access get
`CARGO_NET_OFFLINE=true`. For jobs with network access, by `--net` or by default,
the runner removes `CARGO_NET_OFFLINE` so the project's Cargo configuration
applies (Cargo defaults to online).
To override Cargo's offline setting, set it inside the command.

The words after `--` follow two rules:

- **One word** is passed verbatim as the runner's `bash -c` command string.
- **Two or more words** are an argv. Each word is POSIX-single-quoted (with
  each `'` escaped as `'\''`) and joined with spaces, except that nonempty
  words consisting only of `[A-Za-z0-9_@%+=:,./-]` are left unquoted for
  readable job records and logs. Bash therefore preserves each argument.

Quote a whole shell command as one word, or pass it as one argument to `sh -c`:

```sh
ck motor run -- 'cargo test -p x 2>&1 | grep FAILED'
ck motor run -- sh -c 'cargo test -p x 2>&1 | grep FAILED'
```

Tests: `command_line_one_word_is_verbatim`,
`command_line_plain_words_stay_readable`,
`command_line_sh_c_round_trips_through_bash`,
`command_line_special_word_round_trips_through_bash`,
`command_line_empty_word_round_trips_through_bash`.

| Exit status | Meaning |
| --- | --- |
| The command's own code | The command exited. |
| 128 + N | Signal N killed the command. |
| 200 | Run refused before start (see the printed reason), or attach refused (unknown job or invalid secret). |
| 201 | Outcome unknown, or the connection was lost. The job ID is printed. |
| 202 | The runner stopped the command at its timeout. |
| 203 | The job was cancelled. |
| 204 | The request could not be built locally, because of bad arguments or a local problem such as the checkout or git; nothing was submitted. Retrying without a change will not help. |
| 205 | The command exited with 0 but a requested file did not reach its intended path or the Linux runner confirmed missing output. |

`run` and `attach` warn on stderr when the runner reports a full disk or missing
output. A disk warning alone does not change the exit status. A
nonzero exit, signal, cancellation or timeout keeps its usual status. The
terminal record, `--record-file` and `attach --status` keep the command's
actual outcome. Reattaching cannot recover output the runner never saved.

When the server reports `rule=disk_full;`, the client does not replace an
existing file. If the contents and executable mode already match, delivery is
complete. Otherwise the client tries to save the returned file beside the
original, using the same name as for a local edit. A missing destination can
still receive the file. Neither write may replace a file created concurrently.
Tests: `disk_full_keeps_existing_files_and_delivers_to_missing_paths`,
`disk_full_replay_reuses_identical_files_without_replacing_them`,
`create_only_install_keeps_a_file_created_during_the_staging_copy`.

A file saved beside a local file counts as incomplete delivery. The message
names the copy. If the destination folder was moved, put it back and use
`ck motor attach` while the server still has the files. A successful delivery
on that attempt returns the command's original exit code. Tests:
`cli_return_on_attach_replaces_no_file_that_was_edited`,
`successful_command_with_one_missing_file_reports_incomplete_delivery`,
`incomplete_file_delivery_leaves_the_recorded_command_result_unchanged`.

If the status is 0 but the terminal record's `pipestatus` holds another code,
`run` and `attach` end with `a part of the last pipe failed: 1, 0` on stderr. The
status stays 0, because the job itself writes these codes. The field covers only
the command's last pipeline ([wire-protocol.md](wire-protocol.md)). `attach
--status` and `--record-file` carry it unchanged. Source:
`crates/motor-module/src/cli/last_pipe.rs`; test:
`run_and_attach_end_with_the_parts_of_a_pipe_that_hides_a_failure`.

Every direct run has a timeout (default 3600 seconds), because a disconnected
caller may never reconnect. Direct runs get
a 12-hour queue-wait budget unless `--queue-wait` sets another and, when the runner supports it, run ahead of
agent jobs; see [scheduling.md](scheduling.md). Source:
`crates/motor-module/src/cli.rs`.

Omit `--hosted` for ordinary builds. They already use the broker and wait
for a free server. `--hosted` is an operator probe: if the broker reports
no free capacity, the probe returns the refusal immediately (exit 200),
even with `--queue-wait`. Without a configured broker, it exits 204 and
submits nothing.

`ck motor run --boat-only` sends one spill-eligible Linux job to a Boat
overflow sandbox without considering registered hosts. It is an operator CLI
flag; the broker accepts it only for accounts allowed Boat-only leases. The job
must have a timeout within the broker's Boat limit and cannot be networked,
marked for [gate priority](scheduling.md#queue-order), or pinned to a host and
VM. With the default settings a Linux job is online, so use `--offline` with
`--boat-only`. Each run counts against the account's Boat start limits.

### Checkouts and WSL

`/Users/...` and `/home/...` checkouts are both ordinary inputs. On Linux and
on Boat the runner serves a `/home` checkout at the caller's own path (see
[job-isolation.md](job-isolation.md#38-caller-root-mapping)); where a runner is
not configured for it, the request is refused before the job starts, and a
direct run prints the reason and exits 200.

Hosted jobs require `workspace_key`, `repository_root`, `cwd` and each sibling
to be under `/Users` or `/home`, including their symlink targets, with no `..`
components, because hosted runners recreate caller paths only under those two
roots. `worktree_roots` does not extend these allowed prefixes. On Windows any
folder on a local drive is allowed instead; see
[Windows folders](#windows-folders).

When run from a main checkout with a separate Git directory, `ck motor run`
uses the checkout itself as the repository root. A linked worktree is refused
if Git does not identify a verifiable main checkout for it; run from the main
checkout instead.

On Windows, `ck-motor` runs natively or inside WSL2. The native program takes
ordinary Windows folders, as [below](#windows-folders). Inside WSL2 the checkout
has to be in the WSL filesystem: one on a Windows drive (`/mnt/c`, `/mnt/C/x`,
or a symlink that resolves into one) is refused before any snapshot or runner
contact, with the message
`ck-motor: this checkout is on a Windows drive (<path>). Under WSL, move it into the WSL filesystem (for example under ~/) and run ck motor there.`
The check covers `workspace_key`, `repository_root`, `cwd` and each sibling, at
the supplied spelling and again after resolving symlinks, and it is applied by
agent `exec.run` and `ck motor run` alike. `/mnt/data`,
`/mnt/cc` and `/mnt/c2` are not Windows drives and are never refused. Drives
under a custom `[automount]` root (for example `/c/...`) are not detected.
Source: `crates/motor-module/src/wsl.rs`.

### Windows folders

Runners know a caller's folder as a path under `/Users` or `/home`. The native
Windows program therefore gives them a stand-in for each folder and translates
their answers back:

| On the computer | In a Linux or macOS job | In a Windows job |
| --- | --- | --- |
| `C:\Users\Ana\shop` | `/Users/win-c/Users/Ana/shop` | `C:\m\Users\win-c\Users\Ana\shop` |
| `D:\work\shop` | `/Users/win-d/work/shop` | `C:\m\Users\win-d\work\shop` |

- **Where the stand-in occurs.** Only in frames to and from a runner, and in the
  lease's `workspace_key_hash` and `repo_hash`. Stored jobs, `ck motor list`,
  replies and logs have the real path. `ck-motor` resolves the folder first, so
  each way to write it (letter case, `\\?\`, a `subst` drive) gives one stand-in.
- **To the runner:** `workspace_key`, `repository_root`, `cwd`, siblings,
  `return_paths` and the names of offered repositories. The command and the
  caller's environment values are sent as they are.
- **From the runner:** output, refusal and progress texts, changed paths,
  returned files and the terminal record, before they are stored. In a Linux or
  macOS job's output `/Users/win-c/Users/Ana/shop/src/a.rs` becomes
  `C:/Users/Ana/shop/src/a.rs`, with forward slashes. In a Windows job's output
  either separator is kept, also where text writes each backslash twice.
- **Record numbers don't change**, because each output record is translated
  alone. If the end of a record cuts the part that names the drive
  (`/Users/win-c/`), that one path keeps the stand-in.
- **`started` has no `path_mapping`** for a native Windows caller, because the
  output of a Windows job is already translated.
- **Files a job writes** are returned byte for byte. A path inside one is the
  path the job saw.

Refused before anything is uploaded, as `hosted_path_outside_roots` with a
sentence that names the folder: a network folder (`\\server\share`, also behind a
drive letter), a volume without a drive letter, a path with `..`, and a name that
a runner cannot hold (a device name such as `aux`, a name ending in a dot or a
space, or one longer than 255 bytes in UTF-8). `return_paths` outside the
checkout are refused as `return_paths_exceeded`, as elsewhere.

Source: `crates/motor-module/src/caller_paths.rs`. Tests: `caller_paths::tests`,
`a_windows_caller_and_its_runner_each_see_their_own_paths`,
`a_windows_folder_is_hashed_by_its_stand_in`,
`a_refused_windows_folder_is_explained_without_the_stand_in`. A sample request and
its records: [test-vectors/windows-caller](../test-vectors/windows-caller/README.md).

### Reattaching after a disconnect

At submission `ck-motor` generates 32 random bytes with the OS CSPRNG, encoded
as 64 lowercase hex characters. Keep the secret private: possession grants
attach, status and cancel for that job, not submission or access to any other
job. Without `--secret-file`, `run` saves the secret in a new file named by job
ID under a per-user `0700` directory in ck-motor's data root, and prints only
the job ID and file path to stderr. `attach JOB_ID` discovers that default file
automatically. For scripts that need a caller-selected path, use:

```sh
ck motor run --secret-file /private/job.key -- 'cargo test'
ck motor attach JOB_ID --secret-file /private/job.key
ck motor attach JOB_ID --secret-file /private/job.key --status
ck motor cancel JOB_ID --secret-file /private/job.key
```

`--secret-file` on `run` creates a new file with mode `0600`, refuses an existing
file (including a symlink), and prints its path instead of the secret. Default
files are created exclusively with mode `0600`. A terminal record keeps the file,
so the finished job stays inspectable, and restarts its clock; every `ck motor`
command sweeps default files older than the 24-hour job retention. If no default
file exists, `attach` reads one line from stdin; `--secret-file PATH` selects an
explicit file. Never place the secret in argv or an environment variable; neither
is an accepted input channel. Do not enable shell tracing while handling it.

`cancel JOB_ID` stops a job whose `ck motor run` process is gone, for example
after it was killed, without resubmitting anything. It finds the secret exactly
as `attach` does: the default file named by the job ID, an explicit
`--secret-file`, or one line on stdin. It sends the direct `exec.cancel`, which
ck-motor admits only for the route that started the job or a caller holding the
job's secret; there is no other fallback, and the secret is never printed.
[By default](#configuration), the CLI first compares the current Git checkout
with the job's saved submitting checkout. A different checkout, a command
outside a checkout, or an unknown submitting checkout is refused with exit
status 204; the diagnostic names the saved checkout when known. Run the cancel
from that checkout, or pass `--force` to skip this check. This is an accident
guard, not an authentication boundary:
every `ck motor` command run by the same OS user on one machine counts as one
caller and can read the same saved secrets. `--force` keeps the existing
secret-based cancellation behavior. The result is one line on stdout:

- `cancelled` — the cancel is durable and the job had not ended yet.
- `already finished: OUTCOME (job_id=ID)` — the job had ended; `OUTCOME` is its
  exit code, signal, timeout, cancellation or refusal.
- Nothing on stdout when the cancel is refused, with the reason on stderr.

The exit status is 0 when the job is cancelled or had already ended, 200 when
ck-motor refuses the cancel (with `--force`, an unknown job ID and a wrong secret
get the same refusal), 201 when the cancel may not have reached ck-motor, and
204 for bad arguments or when the checkout cannot be matched. The command does
not wait for the job to end; `attach JOB_ID` then shows its final output. A saved
default secret file is kept, so `attach` can still read it.

`attach` and `cancel` also take a job ID's first 13 characters or more. They need
the whole ID to find the job's secret, so they first ask ck-motor for it with
`hosted.find_job`, a direct-only operation. It answers only if exactly one job in
the store fits, ended jobs included. If several fit, the refusal lists them. A full
ID is never looked up, so `attach` can still wait for a ck-motor that restarts.
When `cancel` finds no secret or can't read its arguments, it names `--any`,
except in the shell of an agent's worker. Source:
`crates/motor-module/src/motor/find_job.rs`; tests:
`a_shortened_id_finds_one_job_and_several_are_listed`,
`cancel_and_attach_take_the_shortened_id_and_name_any`.

`cancel JOB_ID --any` ends a job that something else on this computer started,
without its secret and from any folder. It resolves the ID as `first` does and
sends `hosted.cancel_any`, a direct-only operation. ck-motor then runs the same
cancel as for the job's own caller, whatever the job's state: a waiting job's
lease is released, a running one is cancelled by its runner. The job record keeps
`ended_by_other`, and every result that ck-motor sends for that job on
`exec.run`, `exec.attach` and `exec.status` carries the `refusal_detail` ``ended
with `ck motor cancel --any` on this computer``. The outcome itself is the same as
for any cancel, and a job that ended on its own first gets no such text. `ck motor
run` prints the text; AFT decides what an agent sees of it. A job that had already
ended is reported with its outcome only, because a stored refusal text can name
servers. Source: `crates/motor-module/src/motor/cancel_any.rs`; tests:
`cancel_any_ends_jobs_of_other_callers_and_tells_them`,
`a_waiting_build_leaves_the_line_and_its_caller_reads_why`.

`list [--platform NAME] [--json]` sends `hosted.list`, also direct-only, and shows
the jobs in the store that haven't ended. It asks neither the broker nor a server.
It must never say anything about CortexKit's servers or other customers, so a
wait reason is one of a few fixed sentences and never the broker's own text. It
shows no command, output, environment or secret either. Source:
`crates/motor-module/src/motor/builds.rs`; test:
`neither_the_text_nor_the_json_says_anything_about_servers_or_other_builds`.
A job is marked `first` from `went_first` in its record, which `ck motor first`
sets, taking it from the project's earlier first job as the broker does. `place`
counts the store's waiting jobs of one platform by age. A job put first and the
oldest waiting job of its project change places, also as at the broker. Jobs of
other computers and accounts aren't in the store, so the number leaves them out
(test: `a_waiting_build_shows_its_place_among_the_waiting_builds_of_its_platform`).
An older ck-motor ignores and drops both record members after a rollback
(test: `a_ck_motor_that_does_not_know_the_marks_still_opens_the_store`).

The shell of an agent's worker (`AFT_GH_SHIM_WORKER=1`) may use `list`, but
`first` and `cancel --any` refuse there with exit status 204 and say whom to ask.

`first JOB_ID` puts one waiting build before the other waiting builds of
its project; other projects' builds keep their places. It accepts a full job ID
or at least its first 13 characters, and refuses a prefix that fits several
waiting builds. It sends `hosted.first`, a direct-only operation that needs no
job secret because it changes only the order. ck-motor finds the job in its
store and passes the job's lease queue key to the broker's
`POST /v1/leases/first`; the broker keeps the order and decides which accounts
may use it. Because customers may not, the overview of `ck motor --help` leaves it
out; `ck motor first --help` works (test:
`the_overview_leaves_out_only_the_command_that_customers_may_not_use`). Exit
status 0 means the build goes first, 200 that it can't, with the reason on
stderr. Source: `crates/motor-module/src/motor/first.rs`.

`attach` replays output from the start in order, then follows a still-running
job to its terminal outcome. If the job wrote more than is kept, a line on stderr
says that older output is missing (test:
`missing_older_output_is_announced_once_and_only_if_it_was_not_shown`). It has
the same exit-code contract as `run`.
`attach JOB_ID --status` prints the JSON state/outcome reply on stdout without
streaming, and a `checkout: PATH` line on stderr (`checkout: unknown` for older
jobs without saved checkout metadata). The JSON includes `checkout` when known.
It exits 0 while running or with the terminal exit code when complete. Ctrl-C
or SIGTERM requests cancellation and waits for the terminal (203); a second
interrupt stops waiting (201). A lost connection does not cancel the job.
While `attach` still waits for ck-motor to answer, no cancel can be sent: Ctrl-C
then ends the command at once with 201, and the job goes on. Tests:
`an_interrupt_ends_an_attach_that_waits_for_ck_motor`,
`an_attach_without_a_daemon_ends_on_an_interrupt`.

When ck-motor restarts, a job whose command provably never started continues as
the same job: ck-motor queues it again and uploads the snapshot it captured at
submission. This covers jobs not yet sent to a server or runner, and Linux jobs
whose server confirms the upload was cut before the command started. A job whose
files were still being copied has no snapshot yet. ck-motor copies the folder
again, unless the caller was already told that the folder is free: then the job
ends `lost_to_restart`, because the folder may have changed (tests:
`files_that_were_still_being_copied_are_copied_again_after_a_restart`,
`a_folder_that_was_called_free_is_not_copied_again_after_a_restart`). A cancel
that arrived first still cancels the job. If a job that was only waiting for a
server uses up its queue-wait budget, it ends `queue_wait_exceeded`, including
when the budget expired before ck-motor returned. ck-motor first releases the
job's old booking. If nobody answers, because the network isn't up yet or the
broker has a fault, it keeps the saved request and tries again within the same
budget (tests: `a_resumed_job_waits_for_the_network_and_then_runs`,
`a_resumed_job_finishes_its_old_machine_once_the_broker_answers`). If the broker
refuses the release, or ck-motor cannot requeue
the job or read the saved request or snapshot, it ends `lost_to_restart` and
can be resubmitted safely. A job that may have started is never sent again.
If `ck motor run` loses its connection because
ck-motor restarted, it waits up to 10 minutes for ck-motor to return and
reattaches. It then asks only for the records after the last output it has
printed; returned files come after all output, so they arrive again whole (test:
`a_reconnected_run_asks_only_for_what_it_has_not_printed`). If that fails, it
prints the attach command.

A hosted job on any platform also goes back to the queue when its upload is cut
while ck-motor keeps running. The runner must prove that nothing started: its
terminal is `transfer_interrupted` with `ran: none`. A lost connection alone
proves nothing, and ck-motor then only reattaches. The job keeps its ID, its
place in the queue, its captured snapshot and its original queue-wait budget,
and the previous booking is finished or released first or alongside. The stream
carries no second `Accepted`. Progress returns to `placement_wait` with
`upload was cut; asking for a server again`, and `exec.status` reports the job
as `queued`, waiting on the same text. This happens at most twice for one job,
and ck-motor restarts keep the count. After that, or if the queue-wait budget
has run out or the snapshot cannot be read, the caller receives the runner's
refusal unchanged. If ck-motor instead recovers the cut upload after a restart
and the original queue-wait budget has expired, it ends `queue_wait_exceeded`.
A cancelled job is never queued again. Tests
(`crates/motor-module/src/motor/cut_upload_tests.rs`):
`cut_upload_is_rebooked_in_place_and_accepted_once`,
`cut_boat_upload_finishes_the_old_booking_before_the_new_lease`,
`third_cut_upload_delivers_the_runners_refusal`,
`cut_upload_count_survives_a_restart`,
`cut_upload_delivers_the_refusal_when_the_queue_budget_runs_out`,
`cut_upload_without_proof_is_not_resubmitted`,
`cancel_during_a_cut_upload_never_books_again` and
`cancel_while_waiting_to_book_again_ends_cancelled`.

When the SSH tunnel to an overflow sandbox ends and neither ck-motor nor the
runner closed it, ck-motor logs one `SSH tunnel ended` warning with the job ID,
ssh's exit status and the last error line that names a cause, without addresses,
users or file paths. Tests:
`lost_tunnel_logs_its_exit_and_last_error_without_blocking_on_stderr`,
`closing_the_tunnel_stops_ssh_without_a_log_line`,
`ending_the_input_keeps_the_replies_and_a_finished_connection_logs_nothing`,
`refused_forward_ends_the_connection_at_once_and_logs_the_cause`.

The route that submitted the job can still attach, check and cancel without a secret. A new
direct route sends `direct_secret` beside `op` and `params` in ck-motor's JSON
envelope. The first live direct submission record alone carries a `direct_job`
object with `job_id` and `secret`. This is not a shared exec type or a runner
frame: it is added after persistence, never replayed, logged, returned by
status, or sent to AFT or Basal. The module hashes the presented secret and
compares fixed-size digests in constant time before contacting the runner.
Wrong, missing and malformed secrets receive the same refusal bytes and exit
code as an unknown job ID; refused credentials do not cause runner I/O. AFT
admission and operations are unchanged.

The following tests cover replay after a module restart, live streaming,
secret non-disclosure, per-job authorization, cancellation, status and CLI
refusal equivalence (`crates/motor-module/tests/it/operator_cli.rs`):
`direct_secret_reattaches_replays_and_never_leaks`,
`direct_secret_attach_streams_a_running_job_and_original_route_needs_no_secret`,
`attached_cli_cancels_with_secret_and_status_is_read_only`,
`direct_secret_grants_only_its_job_and_no_additional_operations`,
`cli_attach_refusals_are_byte_identical_and_secret_file_hides_the_secret`.
`ck motor cancel` is covered by `cli_cancel_ends_a_running_job_with_killed_cancel`,
`cli_cancel_reports_a_finished_job_and_exits_zero`,
`cli_cancel_of_an_unknown_job_fails_without_runner_io` and
`cli_cancel_with_a_wrong_secret_is_refused_like_an_unknown_job` in the same
file. CLI unit tests: `secret_file_is_private_new_and_never_overwrites`,
`attach_never_accepts_an_argv_secret_or_echoes_it`,
`cancel_never_accepts_an_argv_secret_or_echoes_it`,
`cancel_line_names_each_way_a_job_can_have_ended`.

## Placement hints

For an operator canary, use `ck motor run --placement HOST/VM -- COMMAND...`.
The flag sends `{host, vm}` as a preference for one Linux run and disables
overflow (`allow_spill: false`). The broker can select another registered host
if the requested placement is unavailable. Check the reported placement before
counting a canary as evidence for a particular host.

If the named host is registered as `explicit_only`, the broker must use that
host or refuse the request. Even then the VM name is a preference. Registered
host and VM names each use 1–64 ASCII letters, digits, dots, underscores or
hyphens. See the [broker's naming rules](../crates/motor-lease/contracts/cloud/runners-contract.md#common-wire-rules).

The hint is saved with the job before leasing. Capacity and provisioning replies
retry the same booking within the queue-wait budget. Other jobs in the same
checkout do not inherit the hint. A `no_host_fits` reply refuses the run before
it starts. The request's network flag must still match the signed lease, and
outbound access, requested or by default, requires `network_routing`.

Tests: `pinned_run_flag_sends_hint_and_disables_overflow_and_fallback`,
`pinned_no_capacity_retries_the_identical_body_then_runs_without_fallback`, and
`pinned_no_host_fits_refuses_without_build_server_correction`. The broker's
canonical lease fixtures are pinned under `crates/motor-lease/contracts/cloud/`.
`python3 scripts/mixed-version.py` checks compatibility with the pinned older
client and runner.
