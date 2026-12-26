# motor-host

Unprivileged TLS admission for broker-leased jobs. In per-job mode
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

`mode` is required: `per_job` on a Linux server, or `local_runner`. The host
refuses to start without it, or with any other value. The additional fields of
per-job mode are:

- `helper_socket` (normally `/run/motor-vm-helper.sock`);
- `resolvers`, an array of public IPv4 strings that every job VM gets as its DNS
  servers;
- `storage`, the filesystem path whose free bytes the storage refusal measures
  (use the root-trusted `/var/lib/motor-vm` bind view, not `/srv/build/vm`);
- `admin_socket`, in a private directory writable by the host user.

`bindings` and `registry_dir`, which older versions needed, are accepted and
ignored.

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

There is no helper in this mode. The runner supplies a fixed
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

`mode: "per_job"` requires the complete `per_job` object documented in
[hosted-host.md](../../docs/hosted-host.md#per-job-mode-settings). A host whose
journal holds per-job state refuses to start in any other mode.

The scheduler durably binds each execution to an account/workspace disk and
image generation before boot. Permit, memory and disk reservations precede
`lease_ok`; same-workspace jobs queue behind the attached disk. Attach never
creates a disk or execution. `run_claim` logs each authenticated Run claim,
while `job_host_stop` records pressure/OOM causes even before
`started`. The [claim log and rate tool](../../docs/hosted-host.md#claim-log-and-rate-comparison)
describe collection and comparison.

### Account image preparation

The first admission for an account prepares its reserved toolchain copy before
the VM boot clock starts. Preparation is coalesced per image generation and
account, and has a separate deadline: 60 seconds plus one second per 64 MiB of
toolchain image, rounded up, capped at 3500 seconds. The host answers with the
image's pinned runner Hello, accepts bounded queued uploads and sends heartbeats
while preparation runs. Expiry refuses the job before start; helper cleanup
removes partial copies before the host releases their reservations. Image
publication still prepares all accounts already known to the host. One copy of
an image is made at a time; a job of an account that has its copy waits for none
of them.

### Per-job replay store

These rules apply to per-job mode, not to the runner's own history store:

1. **Persist before publication.** `motor-host` holds the single runner
   connection and stores `started`, output, returned-file records/chunks,
   manifest and terminal under `<journal_dir>/replay/<job UUID>/`, outside
   SQLite. Fixed-size output segments, separate chunk files and `index.json`
   are synced before the watermark advances or callers see frames. Up to four
   returned-file chunks share one sync; every later record waits for it. Host restart
   resumes the runner stream from that watermark and drops duplicates. A job
   whose Run the host had not begun to send is ended as refused before start,
   and its VM is stopped. The reason is `transfer_interrupted`, so ck-motor asks
   for another server and sends the job there. Tests:
   `a_restart_ends_a_booted_job_whose_run_was_never_sent_and_spares_a_delivered_one`,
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
   answered from the store. They reach the runner at once, even while a slow
   caller still has a long replay to read. Attach creates no execution and sends no second
   usage report. Tests:
   `live_controls_use_the_single_runner_connection_and_ended_controls_use_the_store`
   (`src/server/job/tests/replay_tests.rs`),
   `a_slow_callers_cancel_does_not_wait_until_it_has_read_the_replay`
   (`src/server/job/tests/reattach_tests.rs`) and
   `attach_never_creates_disk_or_execution_live_ended_or_after_restart`
   (`tests/it/job_admission.rs`).
4. **Retain through attach eligibility.** Output, `started`, manifest, terminal,
   lease and billing records remain for 24 hours plus the 300-second attach-token
   lifetime after the later of job end and the end of the job's usage report.
   A report ends when the broker accepts it, or when the host will never send it
   again: a final error, a request the broker calls malformed, or 30 days of
   failed attempts. An unreadable reply or a failed connection ends nothing. A
   report that an earlier version dropped without recording why counts as ended
   when this version first starts. Existing open-lease,
   unqueued-usage, retry and unexpired-token holds still apply. Returned-file
   chunks expire one hour after job end; subsequent replay retains the manifest
   with those entries `expired`. The end-of-job reservation becomes retained
   replay bytes until deletion. Test:
   `fake_clock_chunk_expiry_and_delayed_usage_acceptance_survive_restart_without_rebilling_attach`
   and `a_finally_refused_usage_report_starts_the_retention_of_its_job`
   (`src/server/job/tests/replay_tests.rs`).

## Admission and durability

The version-1 lease handshake (`lease_hello`, requester challenge, and result)
and its fixed wire formats and cryptography come from `motor-lease`. The host
fetches the pinned issuer's JWKS at startup, every ten minutes, and at most once a
minute after authentication fails. An empty or failed JSON Web Key Set (JWKS)
fetch preserves the last successfully fetched broker public-key set. No public
keys means no admission. Requester-key binding precedes the
challenge; signature verification precedes every disk operation and VM start.

Job tokens follow the mirrored CLOUD contract and use the full `linux-x64`
platform name, lowercase UUIDv7 job IDs and nullable placement VM field. In per-job mode,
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

Strictly newer pre-admission tokens close
the older connection and wait for its lifecycle refusal before taking over its
single share. An admission event received while replacement or expiry is pending
keeps the original job admitted: the replacement is refused and no zero-expiry
settlement is created.
Disconnection alone never proves that a delivered lease did not start.

Connections wait on retained watch notifications for admission, refusal,
replacement and closure, not a periodic mutex poll. A separate expiry timer
bounds pre-admission waiting and is disarmed after admission. Host-full and
expiry refusals keep their actual wire reasons; a replacement whose original
job was admitted gets `auth`. Missing lease records are checked without panicking
under the shared host lock.

No-start endings create idempotent `zero_usage` journal entries. The billing
owner consumes them alongside real terminal frames, using host observations only.
A lifecycle connection starts with an additive `event_replay {through_seq}`
watermark; existing event and acknowledgement frames are unchanged. Events at or
below the watermark are replay: started is stamped at host restart and terminal
at the previous `last_alive`. Without a watermark, all events are conservatively
replay. A wholly unobserved run settles zero, never guest-reported elapsed time.

At the runtime cap the watchdog journals a cancel.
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
these records without reaching a guest.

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

On a host with its own runner, a finished job's records are kept for one hour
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
The host refuses new jobs for a closed account. In per-job mode it then deletes
the account's checkout disks; [hosted-host.md](../../docs/hosted-host.md)
describes that.

A job in a heartbeat reply's `ignored` list no longer belongs to this host.
The host records its revocation before acknowledging the heartbeat, refuses
the old run token with `auth`, and queues a durable cancel for the
runner. The revocation survives restarts and in-flight delivery. A later usage
report refused with `409 job_conflict` is expected after a replacement: the
host logs it once and removes the report from the outbox instead of retrying.
`heartbeat_ignored_running_job_is_cancelled_even_after_restart` and
`heartbeat_ignored_reserved_job_refuses_old_token_and_inflight_delivery` cover
the two races.

The mode-0600 admin socket uses four-byte big-endian length-prefixed JSON. A
request names its runner or job in `tenant`, with one guest control operation: `drain` with
`deadline_s` and `exit_after`, `resume`, `cancel` with `job_id`, `status`, or
`diagnostics` with an optional fixed HTTPS probe. Only
those typed requests are forwarded on port 54; none is accepted on the TLS job
path by the host admin service.

### Capacity advertisement and storage refusal

A registered host reads the root-owned `/etc/motor-host/capacity.json`, which
`script/hosted-host/hosted_host.py` also reads. It must hold exactly the six byte values
(`windows_vm_bytes`, `host_reserve_bytes`, `jobs_min_bytes`,
`storage_margin_bytes`, `growth_allowance_bytes`,
`tenant_memory_reserve_bytes`), each a non-negative integer, with
`jobs_min_bytes` at least 1, and be a regular file owned by root that neither
its group nor other users can write. The host re-reads it on every probe.

Before every admission and every heartbeat the host measures the capacity file
and `statvfs` free bytes (`f_bavail * f_frsize`) of `storage`. The storage
threshold is `storage_margin_bytes`. Below it, or when the probe fails or the capacity file is
unusable, a latch sets: new runs are refused with `host_full`, heartbeats still go
out with `free_vcpus: 0`, and `host_storage_low` is logged once per transition.
The latch clears only on a successful probe at or above the threshold plus
`storage_margin_bytes` (`host_storage_recovered`). The host starts latched, so a
restart cannot skip that margin. Only new work is refused: a lease already
delivered to the runner may still be replaced, and admitted jobs keep running and
allocating. The threshold in use is logged once at start
(`host_storage_floor`).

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
refusals apply as on other hosts. A changed identity applies to subsequent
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
option, the runner inside a job VM listens on vsock.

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
Actual VM starts, cgroup enforcement, root-owned file permissions and free-space
accounting on the operator filesystem need a test on a real server; the portable
tests do not cover them.

## Qualification-only broker transport

An optional `fake_broker_url` in the host JSON config redirects broker HTTP and
JWKS fetching to one loopback HTTP origin (`http://127.0.0.1:PORT` or
`http://[::1]:PORT`). It is not read from the environment. The config path and
its ancestors must be root-owned, non-symlink and not writable by group/other;
`listen` must also be loopback. Startup emits a warning naming the override.
Redirects are refused, and token `iss` verification remains pinned to the normal
broker identity used by the fake broker's fixtures. Without this field the
production broker/JWKS URLs are unchanged. Never enable this field for a
customer-serving host.

Guest initialization and job-relay failures are `lease_refused` with
`reason: "internal_failure"`, not retryable capacity. Host logs retain the exact
guest/helper error; clients receive
only the generic typed reason. Actual capacity/host-full/expiry/auth refusals keep
their previous meanings. The hosted client recognizes internal failure both in
the lease prelude and after lease acceptance while awaiting the runner Hello,
and does not request replacement leases for it.
