# motor-host

Unprivileged TLS admission for broker-leased jobs. In tenant and per-job modes
the helper owns VM paths, disks, cgroups, TAPs and cache credentials; this process
sends bounded identities and helper operations, never key bytes. In local-runner
mode it relays jobs to a runner on the same host without a helper.

Run `motor-host <config.json>` as the service account authorized to reach the
helper or runner. It requires a PEM certificate and PEM private key, not a
public-CA certificate: clients compare the certificate's SubjectPublicKeyInfo (SPKI),
which identifies its public key, with the SHA-256 pin supplied in the broker's
lease response.

Configuration is a closed JSON object. The shared fields include:

- `host_id`, `listen` (a socket address), `certificate`, `private_key`;
- `host_signing_key`, a host-private file containing a raw 32-byte Ed25519 seed
  registered with the broker (separate from the TLS key);
- `journal_dir`, the durable host journal directory.

Tenant mode is the default. Its additional fields are:

- `helper_socket` (normally `/run/motor-vm-helper.sock`);
- `bindings` (normally `/etc/motor-host/tenants.json`), the provisioner's VM to
  `{tenant, sub}` map;
- `registry_dir` (normally `/etc/motor-vm-helper/tenants`), readable root-managed
  helper registry files supplying ceilings, sizes, tap indices and idle policy;
- `resolvers`, an array of public IPv4 strings matching provisioning;
- `storage`, the filesystem path whose available bytes cover suspend snapshots
  (use the root-trusted `/var/lib/motor-vm` bind view, not `/srv/build/vm`);
- `admin_socket`, in a private directory writable by the host user.

## Keys and enrollment

`motor-host keygen --signing-key <path> --tls-cert <path> --tls-key <path>
--host-id <id> --endpoint <public IPv4>:<port>` creates the raw 32-byte host
signing seed and a self-signed Ed25519 TLS certificate and PKCS#8 key, each mode
0600 and owned by the calling user (run it as the host user). It refuses before
writing anything if any of the three files exists. `motor-host show-enrollment
<config.json> --endpoint <public IPv4>:<port>` recomputes the facts from an
existing config's files. Both print the broker's `register-host` arguments,
`host_id`, `public_key_hex` (64 lowercase hex), `endpoint`,
`endpoint_spki_sha256` (unpadded base64url SHA-256 of the certificate's DER
SubjectPublicKeyInfo, computed as the hosted client's pin check does) and
`platform`, one labelled line each, then the filled-in
`register-host` line. Values outside the contract's grammar are refused: the
endpoint normally requires a public IPv4 address with an explicit port.
Local-runner enrollment uses `motor-host keygen --config <config.json> --endpoint
<IPv4>:<port>` or the same `show-enrollment` form above. It accepts an RFC 1918
IPv4 endpoint as well and prints the configured `platform` instead of `linux-x64`.
With a config, the endpoint port must be the listen port, the listen address must
be `0.0.0.0` or the endpoint's own address, and `fake_broker_url` must be absent.
`show-enrollment` also requires a TLS key matching the certificate.
`tests/it/enroll.rs` checks the output against an RFC 8032 seed and an OpenSSL-made
certificate whose pin OpenSSL computed.

`systemd/motor-host.service` runs the agent as the `motor-host` system user,
after and requiring `motor-vm-helper.service`. `script/hosted-host/install.sh`
installs it with the configs; see [docs/hosted-host.md](../../docs/hosted-host.md).

The agent derives the guest address and gateway from the registered tap index.
Guest hostnames use that index, and machine IDs derive from host, subject and VM
identity. Fresh starts receive `attach_tenant`; restored guests receive only
`post_restore`, with fresh host time and entropy. Adoption of an already initialized
generation skips initialization and rebuilds its CPU quota from the journal.

## Local-runner mode

Use `mode: "local_runner"` with the required `local_runner` object. Every field
is required with no default, except `report_reservation`:

- `platform`: `macos-arm64`, `windows-x64`, or `linux-x64`. The host refuses
  startup if the platform does not match its OS and architecture. Windows
  supports only this mode.
- `accounts`: a non-empty list of `acct:<ULID>` or `org:<ULID>` subjects. Use
  the same list in the broker's host registration. The host checks both Run and
  Attach leases for an exact subject match before contacting the runner.
- `job_channel`, `event_channel`, `admin_channel`: the runner's jobs, events,
  and admin channel paths or pipe names. On macOS, the host requires a trusted
  socket directory and checks the runner's peer UID against the directory owner.
  On Windows, it checks that the process serving each pipe is the running
  `MotorRunner` service. These checks happen before the host sends any frame.
- `report_reservation` (default `false`): on `macos-arm64`, send
  `reservation_active: true` in the heartbeat from the moment a whole-machine
  hold is requested until it ends, both while it waits and once granted. When
  the runner's status names the hold's expiry, `reservation_until_ms` carries it
  and is never sent without `reservation_active`. This setting is the only
  switch for both members. The broker refuses a whole heartbeat over a member
  it doesn't know, so deploy the broker first: turn the setting on, and install
  a host version that sends `reservation_until_ms`, only after the broker
  accepts both members. Turn it off again before rolling back to a broker that
  does not.

There is no helper or tenant binding in this mode. The runner supplies a fixed
VM size per slot, and each new job takes one slot. The lease's vCPU count must
equal the runner's VM size and its memory must fit. There is no memory burst.

The host reads runner `status` over the admin channel with a five-second
deadline. Heartbeat `free_vcpus` and `free_mem_mib` are the available slot count
times the per-slot vCPU and memory sizes. The heartbeat carries runner drain
state, a waiting hold's `accept_until_ms`, and warm workspace hashes the host can
attribute to a single allowed `acct:` subject. A granted hold alone leaves the
host healthy with zero free capacity. A status timeout, error, or unusable reply
clears the snapshot: the host reports `healthy: false` and zero free rather than
reusing capacity.

The macOS and Windows runner installers generate matching runner and host
settings; see [Installing the runner](../../docs/runner-install.md#macos-and-windows-hosts).

## Per-job mode

The host config defaults to `mode: "tenant"`, but a host whose journal holds
per-job state refuses to start in any mode other than `per_job`. `mode: "per_job"` requires the
complete `per_job` object documented in
[hosted-host.md](../../docs/hosted-host.md#per-job-mode-settings). The executable
currently refuses per-job startup. The image recipe does not yet produce the
job `rootfs.ext4`/`toolchain.ext4`, and no production path writes the guest's
`/run/motor/runner-args`; the library/runtime implementation below is not an
end-to-end deployment procedure.

The scheduler durably binds each execution to an account/workspace disk and
image generation before boot. Permit, memory and disk reservations precede
`lease_ok`; same-workspace jobs queue behind the attached disk. Attach never
creates a disk or execution. `run_claim` logs each authenticated Run claim in
both modes, while `job_host_stop` records pressure/OOM causes even before
`started`. The [claim log and rate tool](../../docs/hosted-host.md#claim-log-and-rate-comparison)
describe collection and comparison.

Rollback keeps placement drained while retained tenant disks recover and the
helper installs its current account credentials into each tenant VM. Installation
failure keeps the pending rollback and drain durable. See
[hosted-host.md](../../docs/hosted-host.md#per-job-mode-rollback).

### Account image preparation

The first admission for an account prepares its reserved toolchain copy before
the VM boot clock starts. Preparation is coalesced per image generation and
account, and has a separate deadline: 60 seconds plus one second per 64 MiB of
toolchain image, rounded up, capped at 3500 seconds. The host answers with the
image's pinned runner Hello, accepts bounded queued uploads and sends heartbeats
while preparation runs. Expiry refuses the job before start; helper cleanup
removes partial copies before the host releases their reservations. Image
publication still prepares all accounts already known to the host.

### Per-job replay store

These rules apply to the per-job implementation, not the tenant runner's own
history store:

1. **Persist before publication.** `motor-host` holds the single runner
   connection and stores `started`, output, returned-file records/chunks,
   manifest and terminal under `<journal_dir>/replay/<job UUID>/`, outside
   SQLite. Fixed-size output segments, separate chunk files and `index.json`
   are synced before the watermark advances or callers see frames. Host restart
   resumes the runner stream from that watermark and drops duplicates. Tests:
   `detached_caller_retains_raw_output_returns_terminal_and_one_usage_across_poweroff_and_restart`
   and `host_down_while_command_finishes_resumes_last_sequence_and_drops_duplicate_output`
   (`src/server/job/tests/replay_tests.rs`).
2. **Bounded replay.** Output is bounded by `REPLAY_BYTES` (64 MiB), with old
   segments retired and truncation persisted. A cursor behind retained output,
   live or attached after restart, gets the earliest retained output with
   `truncated_before_seq`, then every retained frame and one terminal. Admission
   reserves that output bound, one segment, metadata/terminal allowance and
   128 MiB of returned-file data. Only the host-observed Run can reduce the
   return reservation to zero, after acceptance with empty `return_paths`.
   Excess return data is refused, excess paths fail in the manifest, and the
   terminal is retained. Tests:
   `far_over_replay_bytes_maximum_returns_restart_and_expiry_stay_reserved` and
   `excessive_return_frames_fail_only_excess_paths_and_keep_terminal`
   (`src/replay/tests/bounds_tests.rs`),
   `slow_live_caller_and_restarted_attach_receive_truncation_then_all_retained_frames`
   and `relayed_run_alone_sets_return_reservation_and_runner_hints_cannot_change_it`
   (`src/server/job/tests/replay_tests.rs`).
3. **No VM needed for ended attaches.** The guest powers off only after the
   terminal is stored and acknowledged. Live `cancel`, `withdraw` and
   `job_status` use the single runner connection; after the terminal they are
   answered from the store. Attach creates no execution and sends no second
   usage report. Tests:
   `live_controls_use_the_single_runner_connection_and_ended_controls_use_the_store`
   (`src/server/job/tests/replay_tests.rs`) and
   `attach_never_creates_disk_or_execution_live_ended_or_after_restart`
   (`tests/it/job_admission.rs`).
4. **Retain through attach eligibility.** Output, `started`, manifest, terminal,
   lease and billing records remain for 24 hours plus the 300-second attach-token
   lifetime after the later of job end and the saved broker usage acceptance.
   Missing usage acceptance does not start deletion. Existing open-lease,
   unqueued-usage, retry and unexpired-token holds still apply. Returned-file
   chunks expire one hour after job end; subsequent replay retains the manifest
   with those entries `expired`. The end-of-job reservation becomes retained
   replay bytes until deletion. Test:
   `fake_clock_chunk_expiry_and_delayed_usage_acceptance_survive_restart_without_rebilling_attach`
   (`src/server/job/tests/replay_tests.rs`).

## Admission and durability

The version-1 lease handshake (`lease_hello`, requester challenge, and result)
and its fixed wire formats and cryptography come from `motor-lease`. The host
fetches the pinned issuer's JWKS at startup, every ten minutes, and at most once a
minute after authentication fails. An empty or failed JSON Web Key Set (JWKS)
fetch preserves the last successfully fetched broker public-key set. No public
keys means no admission. Tenant binding and requester-key binding precede
the challenge; signature verification precedes every wake and disk operation.

Job tokens follow the mirrored CLOUD contract and use the full `linux-x64`
platform name, lowercase UUIDv7 job IDs and nullable placement VM field. In
tenant mode, a null or unknown VM has no provisioned tenant binding and is refused
with `auth`; the host does not invent a tenant placement for it. In per-job mode,
workspace disks are bound to the token's account and workspace hash; a placement
hint never grants access to another workspace's disk.

The host's durable state lives in SQLite at `<journal_dir>/store.db`, opened
through the fleet's `cortexkit-store` layer (single-writer lease, versioned
migrations, removals journal). Each state change is one transaction holding
only the entries that changed, committed durably before the host acts on it.
Its lease states, current token issue time, delivered flag, nonce replay set,
acknowledged lifecycle event numbers and highest client-output sequence numbers
survive restart. A failed write authorizes neither relay delivery nor an
acknowledgement. The host records each higher output sequence before writing it
to a client. A finished job's records leave through the removals journal
(`<journal_dir>/removals/journal`), so an older copy of the database can't bring
them back.

The first start of this version imports the earlier whole-file
`<journal_dir>/journal.json` and renames it to `journal.json.imported`. To go
back to an older motor-host, stop motor-host, run
`motor-host export-journal <journal_dir>`, which writes `journal.json` from the
database, and start the older binary; the next start of this version imports
that file again.

Every run token checks the tenant ceiling, including while the VM is warm. RAM
kill caps are not summed for admission. Strictly newer pre-admission tokens close
the older connection and wait for its lifecycle refusal before taking over its
single share. An admission event received while replacement or expiry is pending
keeps the original job admitted: the replacement is refused and no zero-expiry
settlement is created.
Disconnection alone never proves that a delivered lease did not start.

Connections wait on retained watch notifications for admission, refusal,
replacement and closure, not a periodic mutex poll. A separate expiry timer
bounds pre-admission waiting and is disarmed after admission. Capacity, host-full
and expiry refusals keep their actual wire reasons; a replacement whose original
job was admitted gets `auth`. Missing lease records are checked without panicking
under the shared host lock.

No-start endings create idempotent `zero_usage` journal entries. The billing
owner consumes them alongside real terminal frames, using host observations only.
A lifecycle connection starts with an additive `event_replay {through_seq}`
watermark; existing event and acknowledgement frames are unchanged. Events at or
below the watermark are replay: started is stamped at host restart and terminal
at the previous `last_alive`. Without a watermark, all events are conservatively
replay. A wholly unobserved run settles zero, never guest-reported elapsed time.

At the runtime cap the watchdog journals a cancel and removes the CPU share.
After another 60 seconds without a runner result on the job relay (port 52) or
a terminal lifecycle event on the event stream (port 53), the watchdog records
the job as lost. Receiving the job-relay result prevents that lost outcome. If
its lifecycle event is missing for 30 seconds, the host instead uses the receipt
time of the job-relay result as the end. A lease not yet accepted by the guest
runner is cancelled at token issue time plus six minutes. Once accepted, a job
may queue under the runner's `queue_wait_limit_s`; an accepted but unstarted
lease is cancelled only at the overall backstop, `iat + max_s + 600` seconds,
using its stored run-token claims.
Lost jobs have a stored empty output truncation marker and unsequenced
`outcome_unknown` terminal, followed by the immutable `hosted_terminal` billing
record. The synthesized empty output uses exec-remote/v1's `bytes` field. Reattaches replay
these records without waking a guest. A pending VM stop rejects new runs with
`capacity`, lets other jobs finish, then stops the VM without a snapshot.

Real terminals are held until their integer billing record is durable, then
written before `hosted_terminal`. Usage is enqueued after that write or after a
60-second delivery grace. Detached results are retrieved through a host-only
attach, never by resubmitting Run. Different broker settlement figures and final
409 replies log `usage_billing_diverged` without changing the caller's figure.
Once a connection owns a decoded Terminal or host-settled final records, later
client bytes are no longer forwarded into the guest. An in-flight closed guest
input write during that drain is a debug event, not a reason to cancel billing
and final delivery. Pre-terminal relay failures remain errors. A terminal stored
for the job is not proof that a particular client connection received its finals.

One broker sender signs heartbeats every 15 seconds and on lifecycle change, and
drains the durable usage outbox. Its counter is fsynced before signing, seeded at
`max(persisted + 1, unix_ms * 1000)` on restart. Retries preserve body bytes and
use fresh timestamps, counters and lowercase-hex signatures from `motor-lease`.
Only one signed request is in flight. A usage report that fails waits on its own
clock, and heartbeats go on meanwhile; a failed heartbeat pauses both. Test:
`heartbeats_stay_on_time_while_the_broker_refuses_a_usage_report`. `usage_conflict`, `job_settled` and
`job_unknown` are final reconciliation errors; other failures retry. After 30
days an entry is archived under `journal_dir/outbox-expired` and the queue moves
on. A 401 emits a key-retirement alert for an operator to check clock reversal.

In tenant mode, a finished job's records are kept for one hour
(`RECORD_RETENTION_MS`) after the job finished, then deleted; the broker keeps
each settled job's billing record for 13 months, so the host holds no billing
history. Deleted are the
lease with its account
identifier, billing state, no-start report, pending cancel, and every queued,
set-aside (including its `outbox-expired` file) or rejected usage request for
the job, plus expired replay nonces. A job is kept whatever its age while its
lease is open, its usage report is computed but not yet queued, or a queued
report is inside its 30-day retry window, and while its token has not
expired. The tick runs a pass every ten minutes, deleting at most
`RETENTION_BATCH` jobs per pass (the next pass follows at once while a backlog
remains), through the same journal write as every other change.

The broker's heartbeat reply lists closed accounts as `closed_subjects`: always
present from the broker, sorted, empty when none of the reported tenants is
closed. A reply without the member (a broker older than account closure)
closes nothing and still confirms the heartbeat.
In shared-tenant VM mode, the host closes only tenants its binding map binds to
a listed subject. It refuses new jobs for a closed tenant and removes the
tenant through the helper once its last job has drained. In one-VM-per-job
mode it deletes the account's checkout disks instead. `docs/hosted-host.md`
describes both.

A job in a heartbeat reply's `ignored` list no longer belongs to this host.
The host records its revocation before acknowledging the heartbeat, refuses
the old run token with `auth`, and queues a durable cancel for the tenant
runner. The revocation survives restarts and in-flight delivery. A later usage
report refused with `409 job_conflict` is expected after a replacement: the
host logs it once and removes the report from the outbox instead of retrying.
`heartbeat_ignored_running_job_is_cancelled_even_after_restart` and
`heartbeat_ignored_reserved_job_refuses_old_token_and_inflight_delivery` cover
the two races.

The read-only `tenant_metrics` helper operation samples the VM's
`memory.current` and its own nftables forward-rule byte counter at start, end and
periodic heartbeats. VM-lifetime `memory.peak` cannot be scoped to one lease
without resetting shared state, so memory is a sampled peak: spikes between the
15-second samples can be missed. Both measurements are null after overlap with
another Reserved, Admitted or Started lease; otherwise they are integer values.
Missing initial samples are not fabricated as zero. All helper and broker I/O
runs outside the host-state mutex.
The helper preserves each registered tenant's named egress counter across other
tenants' enable/disable transactions and across helper reconciliation, so a solo
job's byte delta does not reset when another tenant starts.

CPU quota remains one vCPU until guest initialization replies, then uses the
current share (at least one). Started leases past their runtime cap leave the
share even after restart. Idle suspension requires a runner idle event, no
Reserved/admitted/started lease, no relay or prelude, continuous idle time and
available bytes at least `guest_ram_mib * 1048576 + host_floor_bytes`. The helper
rechecks space and quiesces the guest before snapshotting.

Helper work is serialized per tenant, never while holding the shared host-state
mutex. Tick, lifecycle and connection-cleanup paths plan quota updates under that
mutex, then apply them outside it. Each quota plan carries a host-side generation;
the per-tenant worker coalesces old plans to the latest desired value and records
the applied generation. These counters are independent of disk generations and
do not add arguments to the privileged `set_cpu_max` RPC.

Suspend candidates are rechecked after the free-space read and after obtaining
the tenant's operation lock. A `suspending` marker makes new admissions for that
tenant return retryable `capacity` without creating a lease. Other tenants can
still admit and close connections during the snapshot. Completion rechecks
idleness and preserves new activity; a successful snapshot clears VM readiness,
so a later connection restores it. Async connection cleanup runs in the blocking
pool rather than issuing helper calls from a destructor on a runtime thread.

The helper's stop and suspend replies have a separate **600-second** bound
because flushing dirty guest pages, and writing guest memory and its durable
snapshot record on suspend, can take minutes. The guest flush limit is 10–300 s,
scaled from `Dirty` plus `Writeback` at 64 MiB/s with 10 s overhead; the helper's
prepare budget is 400 s, below the host's 600 s reply deadline. Suspend shares
a 540 s budget between prepare, pause and memory-image creation, leaving 60 s
for durable metadata and cleanup. Ordinary helper replies and control writes
retain their 60-second bounds. The reply budget also
limits continuation reads, so a partial response cannot restart the full wait.
Helper failures log operation, tenant, budget and elapsed time; `host_tick_failed`
includes the error chain. Heartbeat publication skips busy/suspending tenant
operations instead of queueing an adopt behind a long snapshot or interpreting
the paused VM as lost. A skipped probe retains prior health rather than claiming
an unverified recovery.

New leases retain the typed retryable `capacity` refusal during suspension.
The current first-party TLS connector budgets 60 seconds for authentication and
runner hello, so waiting through a large snapshot can outlast the client even
when the token's admission window is longer. Host-only deployment therefore does
not promise that wait; callers retry once the snapshot completes. A portable
slow-suspend test verifies the refusal and that a later connection restores the
tenant, while other tenants can still admit and close connections.

The mode-0600 admin socket uses four-byte big-endian length-prefixed JSON. A
request combines `tenant` with one guest control operation: `drain` with
`deadline_s` and `exit_after`, `resume`, `cancel` with `job_id`, `status`, or
`diagnostics` with an optional fixed HTTPS probe. Only
those typed requests are forwarded on port 54; none is accepted on the TLS job
path by the host admin service.

### Capacity advertisement and storage refusal

A registered host reads `/etc/motor-host/capacity.json`, the same root-owned
file provisioning and the helper read. It must hold exactly the six byte values
(`windows_vm_bytes`, `host_reserve_bytes`, `jobs_min_bytes`,
`storage_margin_bytes`, `growth_allowance_bytes`,
`tenant_memory_reserve_bytes`), each a non-negative integer, with
`jobs_min_bytes` at least 1, and be a regular file owned by root that neither
its group nor other users can write. The host re-reads it on every probe.

Before every admission and every heartbeat the host measures the capacity file
and `statvfs` free bytes (`f_bavail * f_frsize`) of `storage`. The storage
threshold is the largest per-tenant `host_floor_bytes` plus the suspend reserve
(the guest RAM when `idle_suspend_s` is above 0, otherwise 0), plus
`storage_margin_bytes`. Below it, or when the probe fails or the capacity file is
unusable, a latch sets: new runs are refused with `host_full`, heartbeats still go
out with `free_vcpus: 0`, and `host_storage_low` is logged once per transition.
The latch clears only on a successful probe at or above the threshold plus
`storage_margin_bytes` (`host_storage_recovered`). The host starts latched, so a
restart cannot skip that margin. Only new work is refused: a lease already
delivered to the runner may still be replaced, and admitted jobs keep running and
allocating. The reserve keeps an idle suspend possible at the threshold.

Heartbeat `free_vcpus` is, per tenant, the permit budget (`max_weight`, or
`vcpu_ceiling` without it) minus the counted claims, whether the VM is running,
stopped, suspended or waking. A tenant runner that fills its own remote compile
cache reports the fill's permits as `fill_permits` in the same `status` health
reply. The guest is root-controlled, so that report may only lower what the
host offers the reporting tenant: while the sample is fresh (30 seconds), those
permits are also subtracted from that tenant's `free_vcpus`, saturating at 0.
The report never raises the VM's CPU quota, which stays at the leases' claims
(one vCPU when idle), and never changes admission, usage or billing. A job
that runs beside its tenant's fill keeps its VM-wide memory peak and egress,
which include the fill: that is the tenant's own usage on its own VM. A wake
or stop discards the fill sample. Giving fills more CPU would need a billed,
host-authorized fill lease from the broker. `free_mem_mib` is, per tenant, memory the guest
can give a job, not the host's: a tenant that is not running advertises its guest
RAM, so the broker can place the lease that wakes it; a running tenant
advertises the `mem_available_bytes` its runner reports in the `status` health
reply, sampled every 15 seconds. Both are floored to MiB and reduced by
`tenant_memory_reserve_bytes` (rounded up to whole MiB), saturating at 0. A running tenant whose reply
lacks the field, whose probe failed, or whose sample is older than 30 seconds
advertises 0 and logs `tenant_memory_unavailable` naming the case. Without a
valid capacity file no memory is advertised. Each heartbeat field is the maximum
over the host's tenants; admission binds a job to its own tenant and stays the
real gate.

When the helper refuses to start a tenant (a typed `start_refused` reply for an
invalid capacity file, a memory misfit, the jobs-slice cap, a resize journal or
activation, and similar host policy), the lease ends before Run with retryable
`host_full`, not `internal_failure`, and `tenant_start_refused` is logged with
the case. The tenant then advertises `free_vcpus: 0` and `free_mem_mib: 0`, and
its leases are refused without calling the helper. The host retries the start
itself at most once every 60 seconds; a successful start restores the
advertisement.

## Sandbox admission mode

`motor-host --sandbox <config.json>` reuses the host admission state machine,
requester challenge, durable journal and ordered `verified_lease` relay without a
VM helper. Its listener is plain length-prefixed JSON on IPv4 loopback only;
the caller must supply a host-key-pinned SSH forward. It does not accept TLS.

The closed configuration object requires `journal_dir`, `job_socket`,
`event_socket`, `admin_socket` and a positive `vcpu_ceiling`. Optional `id_file`
and `port` use defaults centralized in `src/sandbox.rs` for Boat (boat.dev), the
sandbox provider. These values are interim until the broker's provider lease
contract is final. There are no TLS, host-signing-key, broker-sender or heartbeat
settings in this mode.

The broker installs the sandbox identity as a root-owned mode-0444 regular file.
Each connection reads it afresh, fails closed if it cannot be read safely, and
requires the signed token's audience and placement to name that sandbox. The
same broker key cache, platform checks, run/attach purpose binding and typed
refusals apply as on tenant VM hosts. A changed identity applies to subsequent
connections, not to a connection already authenticated.

One token rule differs. CLOUD's contract makes a Boat token's `mem_mib` the
chosen sandbox size's usable memory, not the fleet formula
`motor_lease::memory_max_mib`. So for a `boat:` audience the endpoint accepts
any `mem_mib` in `motor_lease::boat_memory_range`: 1 GiB per leased vCPU up to
the formula. ck-motor applies the same range before it connects. A first-party
host still requires the formula exactly. The `motor-module`
`hosted::sandbox_tests` drive ck-motor's real lease authentication against
this endpoint with tokens shaped like CLOUD's Boat lease vector.

Every `lease_refused` the endpoint sends is also logged as a `lease_refused`
record. The record carries `stage` (`lease_hello`, `challenge` or
`admission_wait`), the wire `reason`, the first failing `check` (for example
`identity`, `kid`, `signature`, `aud`, `mem_mib`, `exp`, `requester_key`,
`challenge_signature` or `admission`) and, once the broker's signature has
verified, the job id as `jti`. It never logs the token, a key or a signature.
`sandbox::tests::sandbox_refusals_name_the_failing_check` and
`motor-lease` `refused_tokens_name_their_first_failed_check` cover the names.

The runner starts with `--tenant-vm --tenant-socket-dir <directory>` and exposes
`jobs.sock`, `events.sock` and `admin.sock` in a pre-created root-owned mode-0700
directory. Those are the three configured endpoint socket paths. The directory's
ancestors must be root-owned and not group/other-writable. Socket nodes are mode
0600; only an owned dead socket is replaced. Without the explicit directory
option, tenant VMs keep their existing vsock listeners.

The watchdog sends per-job cancellation through the runner's admin socket at
`max_s`, including after a client disconnect. There is no outside CPU-cutoff
authority inside a provider sandbox. No usage or heartbeat is posted, no local
billing settlement is synthesized, and runner terminals are relayed without
`hosted_terminal`: only the broker's provider adapter can measure billable usage.

Portable `sandbox::tests` cover fake-broker admission, audience and identity
changes, requester proofs, reattach, exact refusal types, non-TLS framing and
disconnected cancellation. `tenant_local::tests` in `motor-runner` cover the
private socket bindings, stale-node policy and tenant-only handlers.

## Verification

`cargo test -p motor-host` runs the portable admission, durable-journal, TLS,
framed relay and helper descriptor tests. `tests/it/` is folded into library tests.
Actual Firecracker restore, cgroup enforcement, root-owned registry permissions
and free-space accounting on the operator filesystem require the dedicated
hosted VM qualification lane; portable tests are not that qualification.

The operator-only fixture
`isolated_sparse_disk_on_loop_filesystem_trips_the_latch_before_the_direct_runner_floor`
(ignored by default; it needs passwordless `sudo` for a loop mount, the root-owned
capacity file, and `mkfs.xfs`) fills a sparse tenant disk on a 512 MiB loop XFS
volume under an admitted lease and checks that new leases are refused below the
storage threshold while free space is still above the direct runner's floor. Run it
by hand on a trusted operator host with
`cargo test -p motor-host --lib -- --ignored isolated_sparse_disk`.

The image qualification must also exercise an unclean stop during a Git write:
verify that the durable host `unclean-stop.json` survives agent/helper restart;
that new work is refused until the guest mounts XFS to replay its log, unmounts,
runs `xfs_repair -n`, remounts and runs `git fsck --full --no-dangling` on retained
bare stores; and that only a successful initialized guest clears the flag.
Inject an XFS-check failure and an unreachable guest and verify the flag stays
set and no Run reaches the runner. A clean start must run none of these checks.
The image needs `xfs_repair` and Git. No tenant filesystem is ever mounted by the
host kernel, and recovery never uses `xfs_repair -L` or deletes disk data.

## Qualification-only broker transport

An optional `fake_broker_url` in the host JSON config redirects broker HTTP and
JWKS fetching to one loopback HTTP origin (`http://127.0.0.1:PORT` or
`http://[::1]:PORT`). It is not read from the environment. The config path and
its ancestors must be root-owned, non-symlink and not writable by group/other;
`listen` must also be loopback. Startup emits a warning naming the override.
Redirects are refused, and token `iss` verification remains pinned to the normal
broker identity used by the fake broker's fixtures. Without this field the
production broker/JWKS URLs are unchanged. Never enable this field for a
customer-serving host. `script/tenant-image/qualify.py` uses it only with an
isolated journal and disposable tenant for operator qualification.

Guest initialization, quota I/O and job-relay failures are `lease_refused` with
`reason: "internal_failure"`, not retryable capacity. Host logs retain the exact
guest/helper error and stage-specific wake/quota/relay records; clients receive
only the generic typed reason. Actual capacity/host-full/expiry/auth refusals keep
their previous meanings. The hosted client recognizes internal failure both in
the lease prelude and after lease acceptance while awaiting the runner Hello,
and does not request replacement leases for it.
