# Runners wire contract

An operator may later lower a settled job's measured usage with evidence. The original settlement
and its reply remain immutable; a separate correction adjusts tenant accounting and, when
metered, restates the settlement hour in the usage ledger. Hosts and clients have no new wire
fields, routes or resend semantics: a different usage report still receives `usage_conflict`.

The broker is `https://runners.cortexkit.io` (`workers/runners`). It is a control plane only:
ck-motor receives a lease and connects directly to the placed host. Job bytes never pass through
the broker. [runners.md](runners.md) covers architecture, operator commands, deployment and key
rotation. The pinned bytes under `test-vectors/runners/` are part of this contract.

## Credentials and job tokens

Client endpoints require `Authorization: Bearer <token>`, with that exact scheme and one space.
The account service issues this machine worker token with protected header `typ: ck-worker+jwt`,
audience `cortexkit-runners` and exactly the claims `account`, `device`, `iat`, `exp`, `aud`, `jti`.
The broker uses `WorkerJwksVerifier` from `packages/account-auth` and the account JWKS at
`https://account.cortexkit.io/.well-known/jwks.json`. The tenant is `acct:` plus the verified
account byte for byte. Any verified account can call the client routes; device is not an
authorization boundary. A runners token is not an account machine principal.

The **job token** is a different credential, signed by the broker for the placed host. It is a
compact JWS with unpadded base64url segments. The header JSON bytes are exactly:

```json
{"alg":"EdDSA","kid":"<signing key id>","typ":"ck-job+jwt"}
```

Payload keys occur in this order, without whitespace:

| Claim | Value |
| --- | --- |
| `iss` | `https://runners.cortexkit.io` |
| `aud` | Placed host id, equal to `placement.host` |
| `sub` | Tenant `acct:<ULID>` |
| `jti` | `job_id` |
| `iat` | `floor(broker_clock_ms / 1000)` at issue |
| `exp` | `iat + 300` |
| `vcpus`, `mem_mib`, `platform`, `net` | Leased resources and options. `mem_mib` is the effective allocation stored for the current placement (the selected host's allocation or the Boat size's usable memory). |
| `placement` | `{"host":"<host id>","vm":"<warm VM id>"}` in that key order, or `vm: null` for cold placement |
| `max_s` | Run limit enforced by the host from job start, not token issue |
| `cnf` | `{"jkt":"<thumbprint>"}` |
| `purpose` | `"run"` from lease; `"attach"` from reattach |
| `workspace_key_hash` | When enabled by the broker, on registered-host placements only: the lease request's `workspace_key_hash` verbatim (`^[A-Za-z0-9_-]{43}$`); after `purpose`, before `cache_write` and `mem_burst_mib` when those claims are present |
| `cache_write` | Optional Boolean on eligible registered-host jobs when enabled by the broker; after `workspace_key_hash` when present, otherwise after `purpose`, and before `mem_burst_mib` |
| `mem_burst_mib` | When enabled by the broker, on registered-host placements only: the placement's burst allowance in whole MiB, fixed at placement by the memory rules of the lease request; always the last payload key |

The temporary broker rollout switch `JOB_TOKEN_WORKSPACE_HASH` emits `workspace_key_hash` only
when its value is exactly the string `"true"`. Otherwise the payload and signed token bytes are
unchanged. When enabled, every run and attach token for a newly recorded job placed on a
registered host includes the job's stored hash, including re-request, re-sign, move, replace and
reattach. Tokens for Boat placements (`placement.host` of the form `boat:<sandbox id>`) never carry
it: the broker chooses Boat sandboxes by workspace itself, so the sandbox has no use for the claim,
and Boat token readers keep rejecting it as an unknown claim. While the claim is optional, a token for a job recorded before the broker stored its
hash may omit it, even with the switch on. The broker stores a hash for every newly recorded job.

The rollout switch `JOB_TOKEN_CACHE_WRITE` defaults off and emits only when its value is exactly
the string `"true"`. Registered-host readers must accept the optional Boolean `cache_write`
before emission: leave the switch off until MOTOR confirms every registered-host reader accepts
it. Absence and `false` grant no job cache writes; `null` and non-Booleans are invalid. The broker
never emits `cache_write:false`; `false` exists only as a reader rule. Boat tokens never contain
the claim and Boat readers reject it.

With `JOB_TOKEN_CACHE_WRITE` off, existing payload and signature bytes remain unchanged. With it
on, emit `cache_write:true` only for registered-host jobs whose account setting allows writes.
The account setting defaults off and is broker-controlled, never client-supplied. The broker
records eligibility with each new job; legacy jobs without it remain off. Run/attach reissue,
re-request, re-sign, move and replace preserve stored eligibility while emission remains enabled;
none re-reads the account setting for eligibility. Disabling emission omits the claim even for
eligible jobs. The claim follows `workspace_key_hash` when present, otherwise `purpose`, and
precedes `mem_burst_mib`, which remains last.

A run admission snapshots the authorization for that execution. Attach never starts an execution
or upgrades its cache access. Hosts enforce create-only writes through a runner-held credential
scoped to the account's shared compile-cache object-key prefix, selected by the token's `sub`;
the claim never grants delete, overwrite or cross-account access. Account disable affects new
jobs; disable emission plus stop/revoke existing writers for immediate
rollback. Usage bodies and billing remain unchanged.

The separate rollout switch `JOB_TOKEN_MEM_BURST` emits `mem_burst_mib` only when its value is
exactly the string `"true"`; it ships as `"false"`. Hosts must accept the optional claim before
the broker emits it: leave the switch off until MOTOR (the host owner) confirms every live host
verifier accepts it. With the switch off, existing payload and signed token bytes are unchanged. With it on,
registered-host run and attach tokens append the claim after `cache_write` when present,
otherwise after `workspace_key_hash` when present, or after `purpose` otherwise. Boat placements
never carry it. The value is the burst allowance stored with the job at placement (see the
memory rules of the lease request). Re-requests, re-signs and reattaches repeat the stored value;
a replacement token carries the allowance computed for the new host.
The host may let the working set exceed `mem_mib` by this bounded amount, but may stop a burst
job first under host memory pressure. File cache never counts towards the working set. Placement,
host fit and the in-flight ledger reserve only `mem_mib`, never the burst allowance.

The rollout switch `JOB_DEFAULT_MEM_REDUCED` selects the smaller default allocation `D1` of the
lease request's memory rules only when its value is exactly the string `"true"`; it ships as
`"false"`. It requires `JOB_TOKEN_MEM_BURST` to be `"true"`, because without the claim a default
job would be limited to `D1`; the deploy preflight refuses any other combination. Hosts and
ck-motor must accept the smaller `mem_mib` and the larger allowance before the broker sends them:
leave the switch off until MOTOR confirms every live verifier accepts. The code that reads the
switch and the change of its value are two separate deploys, so that no older broker isolate
signs a `D1` allocation with the allowance of the earlier rule. With the switch off, allocations,
allowances and signed token bytes are unchanged. Switching it off again affects new placements
only: a job keeps its stored allocation and allowance.

`cnf.jkt` is the unpadded base64url SHA-256 RFC 7638 thumbprint of the UTF-8 JSON
`{"crv":"Ed25519","kty":"OKP","x":"<requester x>"}`. The token is bound to the requester key.

Hosts check expiration at connect only. They reject any other `alg` or `typ`, unknown `kid`, any
`crit` header, wrong `iss` or `aud`, any purpose other than `run` or `attach`, and extra or missing
claims, except that registered-host readers must accept optional Boolean `cache_write` before
its emission as described above, and hosts must accept `mem_burst_mib` as optional before its
rollout. When it is present, a host accepts a whole-MiB value that equals
`min(floor(mem_mib / 2), 8192)`, or, when `mem_mib < 2048 × vcpus`, any value with
`mem_mib + mem_burst_mib ≤ 2048 × vcpus + min(1024 × vcpus, 8192)`. It refuses every other value
like any other bad claim. The second form admits an allocation below 2048 MiB per vCPU without
the host having to know which per-job ceiling the broker used. Hosts must also accept
`workspace_key_hash` as optional during rollout and validate
it against `^[A-Za-z0-9_-]{43}$` when present. Hosts may require it only after the operator announces
the switch is on everywhere and confirms no hashless legacy job is still unsettled or inside its
reattach window. Such jobs cannot be created anymore and age out within the 6-hour run limit plus
the 24-hour settled-reattach window. Host executions are keyed by `jti`: a `run` token starts an
execution only if none exists for that job; later tokens reconnect without starting another
execution or restarting `max_s`.
An `attach` token never starts an execution. A `run` token for an ended execution is refused. An
`attach` token for an ended execution is accepted while the host retains the job's terminal
record: the host replays the retained output and terminal records and reports no further usage.
These are host obligations, not execution logic implemented in the broker.

`GET /.well-known/jwks.json` is unauthenticated and returns 200 `{"keys":[…]}` with
`Cache-Control: public, max-age=300`. Each key is
`{kty:"OKP",crv:"Ed25519",x,kid,alg:"EdDSA",use:"sig"}`. The current key is first, followed by next
and previous when configured. Each `x` is the unpadded base64url 32-byte public key derived from
the corresponding Ed25519 seed. There is never a `d` member. Only current signs; previous remains
usable for verification while configured. Machine worker tokens use the account JWKS, never
this endpoint.

Hosts refetch this set every 10 minutes, and immediately when a job token names a `kid` they don't
hold, at most once a minute. A failed fetch keeps the last good set. Rotation publishes the next
key at least 7 days before it starts signing, so a host that refetches on schedule never sees an
unknown `kid` in normal operation.

## Common wire rules

Routing comes first. A wrong method or unknown path is 404 `{"error":"not_found"}` before any
authentication or body check, with no writes. Unexpected failures return 500
`{"error":"internal"}`, never backend text or a stack.

Bodies are UTF-8 JSON. A POST requires media type `application/json`; parameters such as
`charset=utf-8` are accepted. Missing or different Content-Type, or more than 65536 raw body
bytes, is 400 `bad_request` at the route's specified check position. Metrics instead has a 16384-byte
limit and returns 413 above it. GET routes have no body and
no Content-Type check. Objects at every nesting level have exactly the documented keys: unknown,
missing or duplicate keys are invalid. Integers are safe JSON numbers without fraction or
exponent. Body field order need not match the canonical order.

| Field | Grammar |
| --- | --- |
| `job_id` | Lowercase UUIDv7: `^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$` |
| `workspace_key_hash`, `repo_hash` | `^[A-Za-z0-9_-]{43}$`: opaque to the broker, which checks only this shape and compares values for equality (see below) |
| `platform`, `host_id`, warm `vm`, non-null `avoid_host` | `^[A-Za-z0-9._-]{1,64}$` |
| Account ULID | `^[0-7][0-9A-HJKMNP-TV-Z]{25}$` |
| Warm `tenant` | `acct:` followed by an account ULID |
| `requester_jwk` | Exactly `{kty:"OKP",crv:"Ed25519",x}`, where `x` is unpadded base64url encoding 32 bytes |
| `endpoint_spki_sha256` | `^[A-Za-z0-9_-]{43}$`: unpadded base64url SHA-256 of the host certificate's DER SubjectPublicKeyInfo (32 bytes) |

The endpoint is `host:port` (bracketed for IPv6), not a URL with a scheme or path. The endpoint
and its SPKI hash come byte-exact from the host registry. Clients use
`endpoint_spki_sha256` to pin the host certificate's public key on the direct TLS connection; it
is not a certificate fingerprint or the host's report-signing Ed25519 key.

`platform` names the operating system and CPU architecture together, for example `linux-x64` or
`linux-arm64`. The broker gives it no other meaning: a lease is placed only on a host whose
registered platform is byte-for-byte the same string. Clients send the platform of the job's
toolchain, and hosts register their own, so hosts of a new architecture just add a new string.

Clients derive `workspace_key_hash` and `repo_hash` as unpadded base64url HMAC-SHA256 under a
per-machine secret salt, over `ck-ws-v1\n<workspace path>` and `ck-repo-v1\n<repository path>`
respectively. Because the salt never leaves the machine, the broker and hosts can match the same
workspace across leases for warm placement without learning or guessing its path.
`test-vectors/runners/lease.json` records a TEST-ONLY salt and inputs that reproduce its values.

Canonical JSON for hashing uses the body keys in each endpoint's listed order and no whitespace;
`requester_jwk`, where present, uses `kty`, `crv`, `x`. The lease hash omits `requester_jwk`, `client` and `wait_s`.
The usage hash covers the full canonical usage body. A host signature instead hashes the raw
request bytes, not canonical JSON.

### Error catalog

Every error body is exactly `{"error":"<code>"}`, with no other member, except `no_host_fits`,
which is exactly `{"error":"no_host_fits","max_vcpus":<integer>,"max_mem_mib":<integer>}` in that member order
and may also carry `reason` at the end (see [Limit per account](#limit-per-account)),
`bad_request`, which may also carry `field` as described below, and `no_capacity`,
which may also carry `reason`, `account_limit`, `first_job_id`, `overflow`, `queue`, `can_go_first` and `overflow_open` as described below.

**The `bad_request` field.** A 400 `bad_request` raised while validating a request body carries an
optional string member `field`, after `error`, naming what failed:
`{"error":"bad_request","field":"timeout_s"}`. Its value is a member path from the broker's own
schema or the fixed value `body`, and never echoes client-supplied names. It is derived as follows:

- A documented member that is missing, of the wrong type, out of range or failing its grammar is
  named by its path, with dots for nested members: `timeout_s`, `placement_hint.host`,
  `requester_jwk.x`. A member of an array element is named without an index: `warm.vm`,
  `running.state`.
- A member the schema doesn't define, at any nesting level, is reported as `body`. The unexpected
  member's own name is never returned.
- A body that isn't JSON or isn't an object is `body`. So is a body the strict JSON rules above
  refuse before any member is identified: invalid UTF-8, a duplicate key, a number with a fraction
  or exponent or outside the safe-integer range, or more than 65536 bytes.
- A rule between members names the member that makes the body invalid: a usage
  `ended_at_ms` before its `started_at_ms` names `ended_at_ms`. A checked value that doesn't match
  the job names that value's member: a finish `run_ms` above `max_s × 1000` names `run_ms`, and a
  usage `vcpus` that differs from the lease names `vcpus`.

When a body has several faults, `field` names one of them; which one is not part of the contract.
A 400 `bad_request` that is not about the body has no `field`: a missing or different
Content-Type, an invalid path `job_id` or path host, and a query string on a host route. `field` is
diagnostic: the broker doesn't log it, and it never changes what the refusal means. Clients must
accept a 400 `bad_request` without `field`. `test-vectors/runners/bad-request.json` records exact
request and reply bytes.

**The `no_capacity` reason.** A 503 `no_capacity` reply to `POST /v1/leases` may carry the
optional string member `reason`, after `error`. It has four values:

- `workspace_busy`: `{"error":"no_capacity","reason":"workspace_busy"}`. At least one server has room
  for this job now, and every server that has room is busy with this job's own tenant and
  workspace. The job waits for its own earlier job, not for capacity.
  `test-vectors/runners/workspace-busy.json` records exact request and reply bytes.
- `project_first`: `{"error":"no_capacity","reason":"project_first","first_job_id":"<queue_key>"}`. A
  server has room for this job now, but that room is kept for another waiting job of the same project,
  which the account put first with [`POST /v1/leases/first`](#post-v1leasesfirst). `first_job_id`,
  directly after `reason`, is that job's `queue_key`. It is present only with this reason.
  `test-vectors/runners/project-first.json` records exact request and reply bytes.
- `account_limit`: the account's own builds take up what it may run at once, so this job waits for them
  and not for a server. The object member `account_limit` follows directly after `reason` and says how
  much that is. It is present only with this reason. See [Limit per account](#limit-per-account).
- `budget_reserved`: `{"error":"no_capacity","reason":"budget_reserved"}`. The account has a fixed
  allowance, and its other unfinished builds have reserved time that this job needs. Much of it comes back
  when they end, because a build is only charged for what it used. So this job waits for them, unlike with
  402 `budget_exhausted`, where the time is used up. The reply carries none of the members below. See
  [Reserved time](#reserved-time). `test-vectors/runners/budget-reserved.json` records exact request and
  reply bytes.

A client must treat a `reason` value it does not know as if the member were absent, and must accept
`no_capacity` without `reason`. No other route sends `reason`.

**The `no_capacity` overflow member.** A 503 `no_capacity` reply to `POST /v1/leases` may carry the
optional object member `overflow`, after `error` and `reason`:
`{"error":"no_capacity","overflow":{"blocked_by":["time_limit"],"max_timeout_s":3600}}`. It means:
Boat takes jobs like this one now, but not this one, because of what the lease asks for.
`blocked_by` lists everything that applies, in this order, and each limit is present only with its
reason, in the same order:

| `blocked_by` | Limit member | Meaning |
| --- | --- | --- |
| `time_limit` | `max_timeout_s` | `timeout_s` is above `BOAT_MAX_TIMEOUT_S` |
| `vcpus` | `max_vcpus` | no Boat size has this many vCPUs with their default memory |
| `memory` | `max_mem_mib` | the stated `mem_mib` is above the largest Boat size for the job's vCPUs, or for `max_vcpus` when `vcpus` applies too. The limit may not be a multiple of 1024, which a stated `mem_mib` must be |

The broker reports what it would refuse whatever `allow_spill` says, so a client that sent `false`
still learns the limits; its own reason for sending `false` isn't listed. An account that
[may not use Boat](#boat-placements) gets the same member as with `false`, and it isn't told that Boat is
closed to it. The member is absent when Boat could take the job (it was offered, or `allow_spill` is `false`
or counts as `false`), when Boat spill is off, has no current image or refuses starts because it isn't paid, for other platforms, and for a binding
placement hint. An absent member never
means that changing the job would help. A present one doesn't promise a faster start: Boat can be
full or briefly paused. A client must accept `no_capacity` with or without it, and must ignore a
`blocked_by` value or a member of `overflow` it does not know. No other route sends it.
`test-vectors/runners/overflow-blocked.json` records exact request and reply bytes.

**The `no_capacity` queue member.** On `macos-arm64`, `windows-x64` and `windows-arm64`, a 503
`no_capacity` reply to `POST /v1/leases` carries the object member `queue`, after `error`, `reason`,
`first_job_id` and `overflow`, when the job is a waiter (see "Waiter reservation"):
`{"error":"no_capacity","queue":{"ahead":5,"reserved_until_ms":1798004400000}}`.

- `ahead`, always present: how many waiters of the same platform, of any account, are older than this
  job and still ask. 0 means that it is the oldest. The count stops at 64. A project's first job counts
  from the place of its project's oldest waiter, and that waiter from the place of the first job. This
  is the order and not a promise: until a job has waited two minutes, free room goes to whichever job
  asks first, and a host can suit a younger job but not an older one.
- `reserved_until_ms`, optional: Unix milliseconds. Every host that could take this job is kept from it
  by a reservation whose end the host stated in its heartbeat (`reservation_until_ms`). With several
  hosts it is the earliest end. A reservation can end sooner. The member is absent when any such host
  is only full, in maintenance, silent or unhealthy, has stated no end, or stated one that has passed.

On `linux-x64` the member never appears: several hosts and Boat serve one queue there, so a place in it
would say little about the wait. A job that isn't a waiter gets no `queue`, such as one with
`workspace_busy` or a binding placement hint. A client must accept `no_capacity` with or without it and
must ignore members of `queue` it does not know. No other route sends it.
`test-vectors/runners/queue-place.json` records exact request and reply bytes, with the heartbeats.

**The `no_capacity` member `can_go_first`.** A 503 `no_capacity` reply to `POST /v1/leases` may carry
`"can_go_first":true`, after `error`, `reason`, `first_job_id`, `overflow` and `queue`. It means that
[`POST /v1/leases/first`](#post-v1leasesfirst) would work for this job now and would put it ahead of at
least one other: the account has the right, the job sent a `queue_key` and is a waiter, it is not first
already, and its project has another waiter that is first or has waited longer. Otherwise the member is
absent; it is never `false`. No other route sends it.

**The `no_capacity` member `overflow_open`.** A 503 `no_capacity` reply to a `POST /v1/leases` with
`allow_spill` `false` may end with `"overflow_open":true`. It means that Boat takes jobs at this time and
that the account may use it, so the same job with `allow_spill` `true` could start sooner. If `overflow` is
there too, the job must also stay within the limits that `overflow` names.

The member is absent, never `false`, when Boat takes no new jobs (not paid for, starts used up, paused after
hanging starts, switched off or without an image), when Boat can't run the platform or the account
[may not use Boat](#boat-placements), and when the broker doesn't know. A client gives no advice to use Boat then.
It is never sent to a lease with `allow_spill` `true`. The broker looks once a minute for each account, and the
member promises no machine: all of them can be busy. It says nothing about `net`, because the broker has no
rule for it. No other route sends it. `test-vectors/runners/overflow-open.json` records exact request and reply bytes.

| Status | Code |
| --- | --- |
| 400 | `bad_request`, `platform_unsupported` |
| 401 | `unauthorized` (client routes), `host_auth_failed` (host routes) |
| 402 | `budget_exhausted`, `no_credit` (lease only); neither carries `Retry-After` |
| 403 | `account_closed`, `boat_only_not_allowed` (lease only), `queue_first_not_allowed` (`POST /v1/leases/first` only); none carries `Retry-After` |
| 404 | `not_found`, `job_unknown`, `not_waiting` (`POST /v1/leases/first` only) |
| 409 | `job_conflict`, `job_admitted`, `job_released`, `job_finished`, `job_settled`, `usage_conflict`, `sandbox_lost` |
| 422 | `no_host_fits` (lease only; never carries `Retry-After`) |
| 500 | `internal` |
| 503 | `no_capacity`, `unavailable`, `replace_pending`; all include `Retry-After`: **10 seconds** for `no_capacity` with `reason: "workspace_busy"`, whatever a Boat refusal or the tenant's Boat start limit would name; 15 seconds for `replace_pending`; for a waiter exactly the wait of its queue, 5 to 30 seconds (see "Waiter reservation"); otherwise 10 to 30 seconds with `reason: "account_limit"` or `"budget_reserved"`, and 5 seconds in all other cases unless a Boat refusal or the tenant's Boat start limit names a longer wait |

The checkout can become free at any moment, so a longer Boat wait must not delay the next request.

Clients treat `usage_conflict`, `job_settled` and `job_unknown` as final for that report, not
retryable transport failures; so are a usage report's `job_conflict` (the job was replaced away
from that host) and a replace's 409 refusals. `job_released` is final for that `job_id`: the client released the job,
or [no host listed it](#unused-place) within ten minutes, and then the client books anew with a new `job_id` and
the same `queue_key`. `sandbox_lost` is final for that job: its Boat sandbox stopped or
failed under the lease, and ck-motor must start a new `job_id`. `no_host_fits` is final for that
lease body: retrying it never succeeds while the registry is unchanged, so the client routes the
job elsewhere or reduces its vCPUs or memory using the reported ceilings. With `reason: "account_limit"`
the ceilings are the account's own, and the answer changes only when the operator raises them. `account_closed` is final for that account: it was
closed (the customer left) and gets no new lease, ever; see [Account closure](#account-closure).
`no_credit` is final for that request, but not for the account: the account pays for its builds from its
credit, the credit is used up, and a new lease works once there is credit again. See
[Paid from credit](#paid-from-credit). Treat a 402 code you don't know as final for that request too.
Host retries after a consumed counter must use a new counter.

### What may change for installed clients

ck-motor, the client on people's computers, becomes public. From its first public version on we don't know
all installed clients, so a change can't wait until every one of them understands it.

- **New members.** A client ignores members of a reply that it doesn't know. So a new member may come at any
  time, even where this document lists the members of a reply exactly.
- **New behavior.** A changed meaning, a changed calculation or a new word by which a client decides goes only
  to a client that names a capability for it in its request, with the member `client` below. All others get
  the old behavior.
- **Too old.** A client that is too old for us to serve gets **426** `{"error":"client_too_old"}`. The code is
  reserved; no route sends it yet. The client shows it as final on every broker route.

**The `client` member.** The bodies of `POST /v1/leases`, `/v1/leases/{job_id}/reattach` and
`/v1/leases/{job_id}/replace` may have the member `client`, last in the canonical order:

```json
"client": {"version": "0.1.0+7d2e5be5", "can": []}
```

- `version`: the client's release, 1 to 64 printable ASCII characters (0x20 to 0x7e). It is only for refusing
  clients that are too old, by comparing the semantic version before the `+` with a lowest release. It never
  decides anything else.
- `can`: the capabilities, 0 to 32 different words in any order, each `^[a-z0-9_]{1,48}$`. The broker ignores
  a word it doesn't know. There are no words yet. Each one is made together with the first changed behavior
  that needs it, and is then described here in one sentence.

Both members are required when `client` is there, and there are no others. A request without `client` comes
from a client from before 28 December 2026 and is served as before. A malformed one is 400 `bad_request` whose
[`field`](#error-catalog) is `client`, `client.version` or `client.can`, or `body` for a member that `client`
doesn't have. All other routes refuse `client` like any member they don't know.

For now the broker only checks `client`. It doesn't store or log it, and no reply depends on it. It is not
part of the lease hash, so a client may send another version, or start or stop sending `client`, when it
repeats a lease request. `test-vectors/runners/client-member.json` records exact request and reply bytes.

Our own servers, which verify the job tokens, are different: we do know them all. A change to the tokens
therefore still waits until MOTOR confirms that every live verifier accepts it, as described under
[Credentials and job tokens](#credentials-and-job-tokens). That section also names ck-motor
once, for the switch `JOB_DEFAULT_MEM_REDUCED`. The switch was turned on before ck-motor's first public
version, when we still knew all its installations.

## Client endpoints

After routing, client authentication precedes Content-Type, size, JSON parsing and all state
access. A missing or invalid token returns 401 `unauthorized` even with no Content-Type, an empty
body or an oversized body; no totals or rows change. Once authenticated, grammar or bound
failures, including a path `job_id`, are 400 `bad_request` without writes.

### POST /v1/leases

The exact body fields, in canonical order, are:

```text
{job_id, vcpus, platform, net, workspace_key_hash, repo_hash,
 placement_hint, avoid_host, timeout_s, requester_jwk, allow_spill[, mem_mib][, placement][, queue_key][, client][, wait_s]}
```

`allow_spill` is a required boolean, described under "Per-lease spill policy" below. `mem_mib` and
`placement` are optional; the brackets above denote optional presence, not JSON syntax. `placement`,
when present, must be exactly the string `"boat"` (see "Boat-only leases" below); any other value,
including `null`, is 400 `bad_request` with `field: "placement"`. Optional `queue_key` is described
under "Waiter reservation" below, and optional `client` under
[What may change for installed clients](#what-may-change-for-installed-clients). `wait_s` is optional
and takes a JSON integer from 0 to 80 inclusive. A wrong type or an integer outside that range
is 400 `bad_request` with `field: "wait_s"`. The common strict JSON rules reject fractional or
exponent spellings and unsafe numbers as `field: "body"`. No other members are accepted.

The canonical lease hash uses this exact member order:

```text
{ job_id, vcpus, platform, net, workspace_key_hash, repo_hash, placement_hint, avoid_host, timeout_s, allow_spill[, mem_mib][, placement][, queue_key] }
```

It omits `requester_jwk`, `client` and `wait_s`. `allow_spill` goes immediately after `timeout_s` with its exact boolean
value (`true` and `false` hash differently). Only when present, the original stated `mem_mib`
is appended after `allow_spill`, before applying the memory floor. Without it, canonical bytes
and hashes are unchanged. A re-request must repeat its presence and exact value, even when two
values would give the same effective memory; otherwise it gets the existing 409 `job_conflict`.
`placement`, only when present, is appended last, after `mem_mib` if that is present, as
`"placement":"boat"`; a lease without it hashes exactly as before. A re-request must repeat its
presence, or it gets 409 `job_conflict`. `queue_key`, only when present, is appended last, after
`placement` if that is present; a lease without it hashes exactly as before. A re-request of the
same `job_id` must repeat its presence and exact value, or it gets 409 `job_conflict`.
`test-vectors/runners/no-spill-lease.json` records `canonical_lease_bytes`, the exact canonical
JSON string hashed, for clients to byte-compare. A re-request must repeat the same `allow_spill`
value or receive 409 `job_conflict` wherever a differing lease hash conflicts.

`vcpus` is 1–64 and `timeout_s` 10–21600 (6 hours). A Boat sandbox takes only a lease whose
`timeout_s` is at most `BOAT_MAX_TIMEOUT_S` (7200 unless the operator lowers it); a longer lease
runs only on a registered host (see [Boat placements](#boat-placements)). `net` is boolean.
Optional `mem_mib` is a positive safe integer multiple of 1024 (whole GiB). A wrong type, zero,
negative or non-multiple is 400 `bad_request` with `field: "mem_mib"`; the common strict JSON
rules still reject fractional/exponent spellings and unsafe numbers as `field: "body"` before
schema validation.

**Memory rules for a registered host.** All values are MiB. `v` is the lease's `vcpus` and `C` is
the selected host's `max_job_mem_mib`, taken as unbounded when it is unknown (NULL).

- `D0 = min(2048 × v, C)` is the default allocation while `JOB_DEFAULT_MEM_REDUCED` is not
  `"true"`.
- `D1 = min(max(4096, ceil(1536 × v / 1024) × 1024), 2048 × v, C)` is the default allocation
  when it is `"true"`: 1536 per vCPU, rounded up to a whole GiB so that an odd vCPU count does
  not give a half-GiB allocation, which host verifiers refuse. It is 2048 for 1 vCPU, 4096 for
  2, 5120 for 3, 6144 for 4, 8192 for 5, 12288 for 8, 17408 for 11 and 24576 for 16, on a host
  whose ceiling is not below those values. `D1` is never above `D0`.
- `L = D0 + min(floor(D0 / 2), 8192)` is the memory limit of a default job. It does not depend on
  the switch.

The effective allocation `m` is the greater of the stated `mem_mib` and the default in force; a
lease that states none gets the default. A smaller stated amount is raised to the default; a
stated amount above the host's ceiling is not reduced and cannot fit. The fit check, in-flight
ledger, persisted job and token's `mem_mib` all use the selected host's effective allocation.

The burst allowance of a placement is `max(min(floor(m / 2), 8192), L − m)`. The limit a host
enforces is `m + allowance` when the token carries `mem_burst_mib`, so that limit is never below
`L`: a job on the smaller default is stopped at the same point as a job on the earlier one, and
stating more memory never lowers the limit. For `m ≥ D0` the allowance is
`min(floor(m / 2), 8192)`, which is every allocation while the switch is off. Examples with the
switch on and `C ≥ 16384`, 8 vCPUs: no stated memory gives `m` 12288 and allowance 12288 (limit
24576, as with the earlier default of 16384 and 8192); 14 GiB stated gives 14336 and 10240;
20 GiB stated gives 20480 and 8192. The broker computes the allowance with the allocation, at
placement, and stores both with the job.

Re-requests, re-signs and reattaches keep the stored allocation and allowance. A job stored
before the allowance was stored uses `min(floor(mem_mib / 2), 8192)` on its stored allocation,
which is the value its earlier tokens carried. A move computes both anew from the original
request and the destination host's ceiling, under the switch value at the time of the move. Boat
sizing has its own rule, under [Boat placements](#boat-placements).

`placement_hint` is JSON `null` or exactly `{host, vm}`, both strings following the common name
grammar, except that `host` may also carry the `boat:` prefix of a Boat placement, so a client can
send back the placement it was last given. A matching selectable warm placement is preferred; an
unusable hint, including any `boat:` hint, falls back to normal placement, except for the binding
explicit-only rule below. Other strings and the requester key follow the grammar table under "Common wire rules" above.

The operator-set D1 `hosts.explicit_only` flag defaults to false. Ordinary placement never uses
an explicit-only host, including warm/affinity matching and fallback, and excludes its ceilings
from `no_host_fits`. The only opt-in is a `placement_hint.host` equal to that host's registered
id. That hint is **binding**, even if its VM is missing or cold: only the named host may be used,
with the usual freshness, health, current-generation, free-capacity and `avoid_host` checks.
Warm selection stays within that host; without a warm match the reply has `vm: null`.
No other host or Boat is allowed, even with `allow_spill: true`.

Binding refusals apply in this order:

1. A binding host on the wrong platform is **422** `{"error":"no_host_fits","max_vcpus":0,"max_mem_mib":0}`.
2. A retired or avoided binding host gives the existing retryable **503**
   `{"error":"no_capacity"}` with `Retry-After: 5`.
3. For any other active binding host whose recorded ceilings cannot ever fit the lease, the reply
   is **422** `no_host_fits`, with both ceilings computed from that host alone and no `Retry-After`,
   even if its snapshot is full or stale. Unknown ceilings cannot establish a permanent refusal.
4. Otherwise, a full, stale, unhealthy, wrong-generation or missing snapshot gives **503**
   `no_capacity` with `Retry-After: 5`. If the host fits but the workspace is busy, the lease
   instead gets `reason: "workspace_busy"` and `Retry-After: 10`.

Binding policy is resolved even for retired or wrong-platform registry rows. Ordinary-host and
unknown-host hints retain their non-binding meaning. Existing jobs and Boat provisioning records
keep their replay semantics after a flag change; the flag governs fresh placement, not revocation.
The real-route vector
`test-vectors/runners/explicit-only-leases.json` pins successful opt-in and full-host refusal bytes.

`avoid_host` is required: JSON `null`, or a host id string matching
`^[A-Za-z0-9._-]{1,64}$` (no `boat:` prefix; a Boat sandbox is not a host). A body without the
key, or with any other value, is 400 `bad_request`. The named host is not selectable for this
lease, even when `placement_hint` names it; unless the hint is binding, placement proceeds through
the other hosts and then Boat spill exactly as if that host had failed selection. ck-motor sends the host it is spilling
away from, so a job leaving a busy machine is never placed back on it. Because the host stays
registered, a platform served only by the avoided host answers `no_capacity` (or spills), not
`platform_unsupported`. A value naming no registered host, and `null`, change nothing. The lease
hash covers `avoid_host`, so a re-request must repeat it exactly; a different value is 409
`job_conflict`.

If the queue records a booking on that host after its latest snapshot, the broker counts the refused
room against that snapshot until the next accepted heartbeat. Repeating `avoid_host` does not charge
the room again, and other jobs can still use the remaining room.

After authentication and schema validation, checks proceed in this order:

1. Read the account's allowance and the claim on `job_id` in D1. A claim belonging to another tenant is
   404 `job_unknown` and reveals none of that job's data. How the broker
   [stores builds](runners.md#how-builds-are-stored) decides who claims a `job_id`: with `BUILD_RECORDS: "rows"` its
   first lease, with `"minutes"` only its booking, which the placement object remembers, so a refused lease leaves nothing. With both,
   a number that another account's build has now, or had within the last hour, is refused at the booking in the same way. A closed account writes no new claim
   (see [Account closure](#account-closure)), and neither does an account whose allowance is 0:
   its lease for a `job_id` that isn't one of its jobs is refused 402 `budget_exhausted`. A job of the
   account goes on to the next steps.
2. Check for an existing job of the account, also one that ended long ago. A release marker takes precedence and gives 409
   `job_released`, even after settlement. Otherwise a settled job is 409 `job_finished`; a reserved
   job ever reported `admitted` or `started` is 409 `job_admitted`. Otherwise an identical lease hash
   returns 201 on the same reservation, with a fresh `run` token for this requester's key. If the
   host has never listed the job, that ends ten minutes after the booking (see [A place that nobody uses](#unused-place)). A
   different hash is 409 `job_conflict`. For an account that is [paid from credit](#paid-from-credit), each
   such 201 needs credit. These replies do not reserve again. With no row and no
   Boat provisioning record for the job, a closed account's lease is refused 403
   `account_closed`, with no placement, Boat call, provisioning record or reservation. Otherwise,
   after the broker deletes job records under the
   [retention rule](runners.md#retention), a lease whose `job_id` (UUIDv7) time falls at or before
   that tenant's deleted period is refused 404 `job_unknown`, so a deleted job id is never accepted
   again. A D1 claim from step 1 remains, as for any refusal.
3. Compute the budget candidate from current totals. For finite allowances,
   `remaining = max(0, allowance − settled_total − reserved_total)` and
   `max_s = min(timeout_s, floor(remaining / (vcpus × 1000)))`; unlimited uses `timeout_s`.
   `reserved_total` counts a build whose Boat sandbox is starting with all the time it will reserve.
   If `max_s` would be larger without `reserved_total`, the job must wait for
   [reserved time](#reserved-time), and is refused below. If it is under 10 even without
   `reserved_total`, the lease is refused 402 `budget_exhausted` at once. Both come
   before anyone is asked for a place: the
   queue and its [reservations](#placement-deadlines-and-metering) are shared by all accounts, so
   a job without budget never waits in it. For an account that is
   [paid from credit](#paid-from-credit), then check its credit. Without credit the lease is refused
   402 `no_credit`, and 503 `unavailable` when the credit can't be read or the account isn't billed or
   isn't active. Reading it can take time, so
   repeat the checks of step 2 afterwards. For an account with a limit, then check whether its other
   builds leave room for this one. If not, the lease is refused here, 503 `no_capacity` or 422
   `no_host_fits`, both with `reason: "account_limit"` (see [Limit per account](#limit-per-account)). A
   job that must wait for reserved time gets 503 `no_capacity` with `reason: "budget_reserved"` here, unless
   it alone is larger than the limit. A
   Boat-only lease passes the same checks before Boat is asked. A job with a Boat provisioning
   record skips this step: it has its room already, and Boat checks the budget itself.
4. Ask for placement. Binding explicit-only hints follow the rule above, without fallback.
   Otherwise, if no registered host, in any status, has the requested platform, return 400
   `platform_unsupported`. If hosts are registered for it but none is active and selectable
   (including when every one is retired), return 503 `no_capacity`, unless no candidate host could ever fit the lease (below), which is 422
   `no_host_fits`. Before returning a refusal, repeat the existing-job check so a concurrent
   successful lease wins over that refusal. A Boat-only lease (`placement: "boat"`) skips this
   step entirely and goes straight to [Boat-only leases](#boat-only-leases). When `allow_spill` is
   `true`, the account [may use Boat](#boat-placements), Boat spill is enabled, `BOAT_SPILL_ENABLED` is
   `"true"`, the platform equals `BOAT_PLATFORM` and `timeout_s` is at most `BOAT_MAX_TIMEOUT_S`,
   either 400 or 503 refusal is replaced by the
    spill path in [Boat placements](#boat-placements), and so is `no_host_fits` when a Boat size
    fits the lease. After `platform_unsupported` or `no_host_fits` only Boat is left. If no Boat size
    fits the lease then, the answer is 422 `no_host_fits`; after `platform_unsupported` its ceilings
    count Boat sizes only. If the sandbox alone is larger than the account's
    [limit](#limit-per-account), the answer is 422 `no_host_fits` with `reason: "account_limit"`.

    A lease that would be refused `workspace_busy` is offered to Boat exactly like a lease
    refused for capacity: `allow_spill`, the account's right to use Boat, the platform, the Boat run limit,
    a size that fits and
    the tenant's Boat limits all apply, and `BOAT_SPILL_ENABLED` off means no offer. When Boat
    takes it, the replies are today's 202 and 201. When Boat does not, the reply is 503
    `no_capacity` with `reason: "workspace_busy"` and `Retry-After: 10`.
    A job Boat accepted (202) keeps Boat's ordinary replies from then on, including Boat's own
    refusal and wait if its sandbox fails to start; only when that record has ended is the lease
    evaluated afresh.

   **Never fits (`no_host_fits`).** The candidates are every `role = 'placement'`, `status = 'active'` host of the
   lease's platform except explicit-only hosts and the one `avoid_host` names. Health, heartbeat
   age, generation and free
   capacity are ignored: they are temporary, so a host that could fit when idle and healthy
   keeps the answer at `no_capacity`. A candidate can fit when its registry per-job ceilings are
   both recorded and `max_job_vcpus ≥ vcpus` and `max_job_mem_mib ≥ effective memory`.
   Selection also enforces each known ceiling, even if the heartbeat reports more free capacity.
   If any candidate's ceiling is unrecorded (NULL), the broker never concludes "never fits" and
   answers exactly as without this rule. With at least one candidate, all ceilings recorded and
   none able to fit, the reply is **422** `{"error":"no_host_fits","max_vcpus":N,"max_mem_mib":M}` with no
   `Retry-After`. Without any candidate (no active host has the platform, or only the avoided host
   does, or all are explicit-only without a binding hint) the codes above apply unchanged. When
   the lease allows spill, Boat is available for its
   platform (enabled, configured, `BOAT_SPILL_ENABLED` `"true"`, with a current image, and
   `timeout_s` at most `BOAT_MAX_TIMEOUT_S`) and a Boat size fits, the lease spills
   instead. `N` is the largest vCPU count that could be placed across the candidates. For each
   host, find the largest `v ≤ max_job_vcpus` whose memory fits: use the clamped default at `v`,
   or the greater of that default and `min(stated mem_mib, max_job_mem_mib)` when memory was stated.
   This reports the host's CPU ceiling at a memory request it can serve; it does not make the
   original oversized request fit. When spill is allowed and Boat is available as above, also
   maximize over Boat sizes: a size contributes the largest
   `v ≤ size.vcpus` for which `max(stated, B(v)) ≤ size.mem_mib` (with `stated` taken as 0
   when the lease states no memory), or 0 if none. `B(v)` is the Boat default of the
   [eligibility rule](#boat-placements).
   `M` is independently the largest `max_job_mem_mib` among those candidate hosts and, only when
   spill is allowed and Boat is available as above, the largest configured usable `mem_mib` among
   its sizes. Do not filter these memory ceilings by the requested vCPUs or memory; the two
   reported maxima may describe different candidates and do not promise that their combination
   fits. A binding wrong-platform host has no eligible candidate and reports both as 0.
   Every `no_host_fits` reply includes both members, including vCPU-only refusals.
   A `no_host_fits` refusal makes no Boat call and leaves no
   `TenantDO` job row, reservation, provisioning hold, pool claim or spill record, so a
   re-request of the same body gets the same answer. `test-vectors/runners/no-host-fits-lease.json`
   pins one such request and its exact reply bytes.
5. Repeat the existing-job check and compute the budget candidate again, because other jobs of the
   account can have reserved or used the budget meanwhile. It is refused by the rules of step 3, 503 with
   `budget_reserved` or 402 `budget_exhausted`, and then the place is given back.
6. Sign outside the transaction, then in one synchronous transaction repeat the existing-job
   check and recompute the limit. Commit only if it still matches the signed candidate, inserting
   the unique job row and reserving `vcpus × max_s × 1000`. The refusals of step 5 apply here too. If only
   the limit has changed, retry signing. Three mismatches return 503 `unavailable` without a reservation.
   A concurrent existing-row hit is not a mismatch attempt and reserves nothing.

Thus reservations cannot exceed remaining budget. Each stored `max_s` equals its token's limit;
separately, each stored reservation equals `vcpus × max_s × 1000`. For example, allowance 25000
with no totals, 2 vCPUs and timeout 100 gives `max_s: 12`, reservation 24000; 20000 gives 10;
19999 refuses. Unlimited, 64 vCPUs and 7200 seconds reserves 460800000; unlimited, 64 vCPUs and
21600 seconds reserves 1382400000. `test-vectors/runners/long-lease.json` pins a 21600-second
lease granted in full and the 400 `bad_request` (`field: "timeout_s"`) for 21601.

<a id="reserved-time"></a>**Reserved time.** A booked job reserves its whole `max_s`, although most builds end long before it. With a
fixed allowance, the account's next build can therefore find too little left, and minutes later enough.
One rule decides what happens then: **a build isn't cut short while other unfinished builds hold reserved
time that it could still get.** It waits until its whole `timeout_s` fits, or until nothing is reserved that would
give it more. Then it starts with what is left, as `max_s`, or is refused 402 `budget_exhausted` if that is
under 10 seconds. So the last hours of an allowance can still be used, and no build waits forever: every
reservation ends with its job, at the latest at the job's deadline.

- The rule also applies if `timeout_s` wouldn't fit even after all others have ended. Waiting then
  still gives the build more time than it would get now.
- Until then the answer is 503 `no_capacity` with `reason: "budget_reserved"`. The build waits in the
  account's line like one [over the limit](#limit-per-account): it keeps its age if it goes on asking, and
  the `Retry-After` is the same. It has no room, no place in the shared queue and no Boat sandbox.
- A build whose Boat sandbox is starting has reserved only its provisioning hold, but counts with all the
  time it will reserve. Otherwise others could take that time, and its sandbox would have started in vain.
- A repeated lease of a booked job never meets this rule, and neither does [replace](#post-v1leasesjob_idreplace).
  An `"unlimited"` account reserves too, but nothing is compared with it.

**Waiting on the line.** An omitted or zero `wait_s` gets the ordinary immediate reply. With the
broker's `LEASE_HOLD` switch off, the broker still validates `wait_s` and replies immediately.
With it on, the broker first tries the ordinary lease. It can hold the HTTP request open, up to
`wait_s` seconds from that attempt, only after an ordinary 503 `no_capacity`. A binding hint, a
drain refusal, a reason such as `workspace_busy` or `account_limit`, or any other reply is sent
immediately. A request over the limits of 64 held requests per account or 256 overall gets the
ordinary refusal without waiting.
Only a job in the shared queue can be held, so even with `wait_s` a refusal can arrive immediately;
the client then waits for `Retry-After` as usual.

Holding doesn't book anything or change the queue rules. The held job counts as about to ask while
it waits and for the second after its deadline: room that it could use isn't given to a younger job. The broker
tries the same lease again when capacity might fit, on a registered host or a rented machine. A grant,
provisioning reply or any other non-holdable result is returned immediately. If the lease again finds no room it
keeps waiting, without extending the deadline. At the deadline the last refusal is returned, with
`Retry-After: 1` if it waited at least 10 seconds. If the waiting connection inside the broker is
cut, for example on a deploy, the broker returns the last refusal with `Retry-After: 1`. Release
or cancellation while waiting ends the request with its last refusal and does not ask again. A
client disconnect ends the hold; if a reservation was already booked, retrying the same `job_id`
finds it as with any lost lease reply.

Placement and budget refusals leave no job and unchanged totals, but retain the D1
claim, if step 1 wrote one. The same tenant can retry after capacity returns or allowance increases; another tenant
gets 404 for a claimed job. Existing-job refusals never mutate its record or totals. Claims, job records and
settlement records are deleted 13 months after they were written or settled
([retention](runners.md#retention)); a deleted job is unknown from then on.

Success is **201** with exactly these fields (the same shape is used by reattach):

```text
{lease_id, job_id, placement:{host,vm}, endpoint, endpoint_spki_sha256,
 job_token, token_expires_at_ms, max_s, reserved_vcpu_ms}
```

`lease_id` is a lowercase UUID. `vm` is a warm VM string or `null` for cold placement. `endpoint`
and `endpoint_spki_sha256` are the placed host's registry values. `job_token` has purpose `run`;
`token_expires_at_ms` is its `exp × 1000`.

A re-request may change `requester_jwk`, `client` or `wait_s`, retaining the same lease id, placement, endpoint,
SPKI hash, run limit and reservation. The new token has a fresh issue time and 300-second life.
The broker remembers the requester key of the job's latest run token; a
[replace](#post-v1leasesjob_idreplace) signs for that key. If a token is expired before
connecting, re-request before admission or use reattach; never
connect with a token whose `token_expires_at_ms` is not after the client's current time. A run-token
re-request or replace extends the host-lost deadline to cover the new admission window, full run
limit and reporting grace; reattach does not. Once a host has taken the job, its
[heartbeats](#placement-deadlines-and-metering) extend it. None of these operations starts another execution.

Placement is not a capacity lock. On a full host, retrying the same lease keeps the same
placement; a job no host has admitted yet can be moved to another registered host with
[replace](#post-v1leasesjob_idreplace). The host can release an unused reservation with a
zero-duration usage report. Otherwise the broker releases it, as follows.

<a id="unused-place"></a>**A place that nobody uses.** A job that its host has never listed 600000 ms after its booking is
released by the broker, exactly as if its client had [released](#post-v1leasesjob_idrelease) it at that moment.
Without this limit an account could renew its tokens for ever and hold places on the hosts for free.

- Any accepted heartbeat of the job's current host that lists the job says that a client has connected there with a
  valid token, whatever the state in it. Hosts list a job as `reserved` for as long as it waits for its checkout or a
  machine, and that can take longer than ten minutes. Such a job is never released in this way, also when the host no
  longer lists it: it may have started and ended between two heartbeats. A move to another host asks that host anew.
- A Boat job is admitted when it is booked, so it is never released in this way either.
- The ten minutes count from the booking, which is also when the first run token was issued. Neither a repeated
  lease nor a [replace](#post-v1leasesjob_idreplace) starts them anew. The last token issued before the ten minutes
  are over stays valid for its five minutes, and a host that admits the job with it cancels the release.
- While the broker itself is out of reach, and for 60 seconds after it is heard again, no job is released in
  this way, because its host may have listed it and had no chance to say so. The job stays booked until then.
- So a client can get 409 `job_released` for a lease, a replace or a reattach of a booking that nobody released.
  It books anew then, with a new `job_id` and the same `queue_key`. The old `job_id` never comes back.

Gate priority is not a lease member: it travels only in the Run frame between ck-motor and the
tenant's runner, so the broker never sees it and placement ignores it.

### POST /v1/leases/first

Puts one of the account's waiting jobs first among the waiting jobs of its project. The body is
exactly `{"job_id": "<queue_key>"}`: the `queue_key` of the waiting job, with the same grammar. The
token is the one for `POST /v1/leases`. A *project* is all jobs with the same account, `repo_hash`
and platform; the route works the same on every platform. What being first does is in "First of its
project" under [Placement](#placement-deadlines-and-metering). The checks run in this order:

1. A closed account gets 403 `account_closed`.
2. An account without the right gets 403 `queue_first_not_allowed`. An operator grants it per account,
   and it is off by default.
3. When the account has no waiting job under that key, the reply is 404 `not_waiting`. The job may be
   placed, silent for 100 seconds, never refused, waiting for its own checkout
   (`workspace_busy`), or belong to another account; the reply does not say which.
4. Otherwise the reply is 200 `{"result":"first","ahead_of":N}`. `N` counts the project's other waiting
   jobs. Any other job of the project that was first no longer is. Repeating the call is harmless.

A client may put a replacement first and then cancel the old job it replaces: the project keeps the old
job's turn. Once the old job has been [released](#post-v1leasesjob_idrelease), or silent for 100 seconds, without having been placed, the first job
takes over its `first_refused_ms` if that is older than its own. Until then, a reservation that falls due
by the old job's age already goes to the first job, and for 35 seconds after the old job's last request
the first job also counts from the old job's place in the queue.

### POST /v1/leases/{job_id}/reattach

The body is exactly `{requester_jwk}`, or `{requester_jwk, client}` with the optional
[`client`](#what-may-change-for-installed-clients). Success is **200** with exactly the lease reply fields:

```text
{lease_id, job_id, placement:{host,vm}, endpoint, endpoint_spki_sha256,
 job_token, token_expires_at_ms, max_s, reserved_vcpu_ms}
```

Lease id, placement, endpoint, SPKI hash, run limit and reservation remain unchanged. The new
`attach` token is bound to the supplied key and has its own `iat` and `exp = iat + 300`. It reserves
and settles nothing and does not move the original deadline. Earlier tokens are not revoked;
they expire at their own `exp`. Only the caller's own account is asked, so another tenant's job is as
unknown as one that doesn't exist or was never booked: 404 `job_unknown`, and so does a job whose records were deleted under the retention rule. For a known
job the broker then decides, in this order:

1. A release marker is 409 `job_released`, even after settlement.
2. A job settled with reason `lost` (a lost Boat sandbox) is 409 `sandbox_lost`.
3. A settled registered-host job (any provider but Boat) whose settlement came from its host's
   usage report (reason `reported`), or that was settled because that report never came (reason
   `host_lost`), with a recorded settlement time `settled_at_ms` such that
   `settled_at_ms + 86400000 > now` (86400 s), returns 200 with an `attach` token and exactly the
   reply an unsettled host job gets: the same lease id, placement, endpoint, SPKI hash, `max_s`
   and `reserved_vcpu_ms`. The host keeps such a job's terminal record and output for 24 hours
   and replays them to an `attach` token, so a client that lost the end of the output can recover
   it. A host that was cut off past the job's deadline may have run it to the end and hold its output just
   the same, so a `host_lost` job is treated alike. If the host has no such record, the token leads to
   nothing. This reattach reserves and settles nothing, changes no totals, writes no usage and changes
   no job field. The window is registered-host only because a Boat sandbox is reused for another
   job and its SSH keys rewritten, so an attach could reach a sandbox now serving someone else.
   A closed account has no such window: once the broker has told its record of the closure, this
   job is 409 `job_finished` like the ones below.
4. Every other settled job is 409 `job_finished`: Boat jobs, jobs settled as
   `released` or `deadline` (or `finished`), and any settled job whose settlement is 86400 s old or
   older or has no recorded settlement time (jobs settled before the time was recorded).

The same rule is checked again after signing, so a job released or settled for any other reason
while its token was being signed is refused with the code above, and a job settled by its host's
usage report or as `host_lost` in that time still gets the token. Lease re-request and release keep answering a
settled job with 409 `job_finished` (or `job_released`) until its record is deleted 13 months
after settlement; from then on they, like reattach, answer 404 `job_unknown`.
`test-vectors/runners/settled-reattach.json`
pins a reattach for a usage-settled host job with the tenant totals before and after it.

### POST /v1/leases/{job_id}/release

The body is exactly `{}` with JSON Content-Type. Authentication still precedes path and body
validation. Unknown, claim-only or another tenant's jobs return 404 `job_unknown`; a settled job
returns 409 `job_finished`; an admitted job returns 409 `job_admitted`, in that order.

The broker itself releases a job that its host has never listed [ten minutes after its booking](#unused-place). All that
follows for a booked job holds for that release too.

**Before the booking.** A job of the account that isn't booked yet is claim-only, so its release answers 404
`job_unknown` too. That means "nothing is booked", and the broker makes it stay true:

- A Boat sandbox that starts for the job (202 `provisioning`) is no longer meant for it. The
  provisioning record ends at once, as if it had expired: its room in the account's
  [limit](#limit-per-account) is free, its hold is charged if a create was sent for it (see "Provisioning
  hold"), and the sandbox is stopped, or never started if the create wasn't sent.
- The job leaves the account's line and the queue all accounts share, with its age. A newer job that has
  taken over its `queue_key` keeps the place.
- A lease request for the job that the broker is still answering books nothing any more. It gets 202
  `provisioning` or 503 `no_capacity`.

Repeating the release changes nothing. A lease request with the same `job_id` that comes after the release
starts over, as after an expired record, so a client that cancels a job must stop asking for it.

**Cancelling while a lease request is open.** The release can overtake a lease request that is still on its
way. The release then answers 404, and the request that arrives after it can still book. The request's own
answer settles it, so a client that cancels keeps the request open:

1. Send the release. If the broker holds the request already, that ends it with its last refusal.
2. Wait for the request's answer, at most 10 seconds. After 503 `no_capacity` nothing is booked. After 201,
   release the booking. After 202 `provisioning`, release again.
3. Without an answer after 10 seconds, release once more, then close the request.

For a booked job success is **202** with exactly `{job_id, release_at_ms}`. The first release records
`release_at_ms = latest_run_token_expires_at_ms + 60000`. Repeated releases before settlement
return the same time and change no totals. Release is delayed cancellation, not immediate
settlement: outstanding run tokens must expire first. A release marker blocks lease re-request
and reattach with 409 `job_released`.

With `HOST_REVOKE_FENCE` off, an `admitted` or `started` heartbeat that wins before settlement clears the marker and keeps
the reservation; a `reserved` heartbeat preserves it. The alarm settles an unadmitted job for
zero charge once release is due, releasing its entire reservation. The marker remains, so
lease re-request and reattach continue returning `job_released`; another release returns
`job_finished`. Usage after release settlement returns `job_settled`.

With `HOST_REVOKE_FENCE=true`, a recorded release also revokes the job on its placed host,
even if that host never reported the job. The alarm settles it at zero only **after the host's
durable-and-stopped acknowledgement or the post-expiry absence proof below, and no earlier than
`release_at_ms`**. An `admitted` or `started` report received before settlement cancels the
release as above: the reservation remains and normal usage bills the run, including elapsed
time up to the host's cancel. This still applies to an admission reported after token expiry.
A `reserved` report does not cancel release, but cannot prove the job absent either. A fresh
host that never acks no longer holds release pending once the token has expired and its latest
fresh, current-generation heartbeat omits the job and both its signed time and broker receive
time are strictly after `until_ms`. Without either proof, release remains pending even past the ordinary job deadline; the
broker checks again at 15-second intervals once release is due. If the host is retired or its
latest heartbeat is older than the 60-second placement freshness window (including no
current-generation snapshot), the broker instead keeps today's
zero-charge settlement at `release_at_ms` without an ack. While the broker itself is out of reach, and
for 60 seconds after it is heard again, the missing report proves nothing, so the release stays pending
(see [After an outage of the broker](runners.md#after-an-outage-of-the-broker)). See the heartbeat fence below.

**Remaining host-lost gap: a released job can run unbilled.** With the switch off, or under the
stale/retired fallback with it on, every executed job should be billed, but this
contract doesn't guarantee it for a released job that a host admits anyway. Billing depends on
that host reporting `admitted` or `started` before `release_at_ms`. If those heartbeats don't
arrive in time, for example because the host can't reach the broker, the alarm settles the job at
zero and its later usage report gets `job_settled`. Hosts narrow the window by refusing to admit a
job whose run token has expired, which leaves at least 60 seconds for the heartbeat.

### POST /v1/leases/{job_id}/replace

Moves a registered-host job that no host has admitted yet to another registered host, keeping the
same job, lease id, run limit and reservation. ck-motor uses it, for example, when the placed host can't start the job soon.

Authentication and path validation are exactly release's, and the body is
exactly `{}`, or `{client}` with the optional [`client`](#what-may-change-for-installed-clients), with JSON
Content-Type. Unknown, claim-only or another tenant's jobs return 404
`job_unknown`. For a known job, in this order:

1. A release marker: 409 `job_released`. The broker sets it itself [ten minutes after the booking](#unused-place),
   however often the job was moved.
2. A settled job: 409 `job_finished`.
3. A job any heartbeat from its current host has reported `admitted` or `started`: 409
   `job_admitted`. A Boat job is admitted at booking, so it is never replaced.
4. Otherwise the job is placed again, under the rules of
   [Placement, deadlines and metering](#placement-deadlines-and-metering), with the original
   lease's platform, vCPUs, optional stated memory, workspace, `placement_hint` and `avoid_host`,
   and with every host the job has already been placed on excluded as `avoid_host` is. The
   current host's refused room counts against its snapshot until its next accepted heartbeat if the
   hold on that host is newer than the snapshot. Earlier hosts are excluded, not charged for refused
   room. The destination host's ceiling determines the effective memory for its hold and token. Only
   registered hosts are considered: replace never spills to Boat, whatever `allow_spill` said.
   A binding explicit-only hint stays binding, so such a job has no other host to move to.
5. If no host is selectable, the answer is **503** `{"error":"no_capacity"}` with
   `Retry-After: 5`, whatever placement's refusal was, and the job stays on its current placement
   unchanged. So is a job recorded before the broker stored what a replace needs (its requester
   key and lease placement inputs), and a job whose run token expired unused while its account has no
   [room](#limit-per-account) for it. For an account that is [paid from credit](#paid-from-credit), so is
   any job while there is no credit, or while it can't be read. The next replace checks both again.
   A job that would get more memory on the new host than its account's limit leaves room for also stays.

Success is **201** with exactly the lease reply fields, for the new host:

```text
{lease_id, job_id, placement:{host,vm}, endpoint, endpoint_spki_sha256,
 job_token, token_expires_at_ms, max_s, reserved_vcpu_ms}
```

`lease_id`, `max_s` and `reserved_vcpu_ms` are unchanged. `placement`, `endpoint` and
`endpoint_spki_sha256` are the new host's. `job_token` is a fresh `run` token for the new host,
bound to the requester key of the job's latest run token (the original lease's key, or the key of
the latest re-request). The reservation and totals don't change. The host-lost deadline is extended
to cover the new run token as described below. Release afterwards still waits for the latest run
token the broker issued, for either host, to expire.

With `HOST_REVOKE_FENCE=true`, before placing or minting any replacement token the broker
records a revocation on the current host and waits for that host's durable-and-stopped ack or
the post-expiry absence proof below. Until the fence is satisfied, replace returns **503**
`{"error":"replace_pending"}` with **`Retry-After: 15`**.
A pending retry changes no placement, reservation, lease identity or totals and does not conflict
with a later retry. An unknown or another host's ack cannot satisfy the fence. After either proof,
the retry may place and mint as above; it still returns `no_capacity` if no alternative fits.
Once revocation begins, **`POST /v1/leases` re-requests also return `replace_pending` with
`Retry-After: 15` for that placement, even after the ack, until the move succeeds**: no new run
token may be issued for the host being revoked. After the move, a re-request re-signs for the
new host as usual. A released job keeps its existing `job_released` refusal instead.

Exception: if the old host is retired or has no current-generation heartbeat within the
60-second placement freshness window, replace proceeds without an ack. This doesn't apply in the first
60 seconds after an outage of the broker itself, when no host has a fresh heartbeat: replace then
returns `replace_pending`. The revocation remains
available to that host until the old run token expires. This is the **remaining host-lost gap**:
the broker cannot enforce a fence on an unreachable host. With the switch off, replace and
lease re-requests behave exactly as before, with no fence or `replace_pending` refusal.

From then on the job belongs to the new host only, and the host it left must not run it:

- The old host's heartbeats that name the job list it in `ignored` and change nothing, whatever
  state they report. A host must stop, or never admit, a job its heartbeat reply lists in
  `ignored` (see the heartbeat endpoint).
- The old host's usage report for the job is refused 409 `job_conflict` and settles nothing.
- Only the new host's heartbeats advance `last_elapsed_ms` or mark the job admitted, so a
  host-lost settlement uses only the new host's proved elapsed time.

**With the switch off, or under the host-lost fallback, if the old host admitted the job anyway**,
typically because ck-motor connected with a run
token issued before the replace and the host admitted it before its next heartbeat, that run is
not billed: its usage report is refused, and the tenant pays only what the new host reports, or
what the host-lost alarm settles from the new host's elapsed time. The broker detects it when the
old host's heartbeat reports the job `admitted` or `started`: the job is listed in `ignored`, and
the broker logs `replaced_job_admitted_by_old_host` with the job id, that host and the current
host. The old host learns from `ignored` that it must stop the run. ck-motor calls replace only
after giving up on starting the job on the old host, so this needs a race with an in-flight
connection. `test-vectors/runners/replace-lease.json` pins a replace, the old host's heartbeat
reply listing the job in `ignored` and the refusal of its usage report.

### POST /v1/leases/{job_id}/finish

Boat placements only (nothing inside a Boat sandbox signs to the broker, so ck-motor reports the
end). An unknown, never booked or other
tenant's job is 404 `job_unknown`. The body is exactly `{outcome, run_ms}`, or
`{outcome, run_ms, cpu_probe}`, with JSON Content-Type;
`outcome` is `exit`, `signal`, `timeout`, `cancelled` or `lost`, and `run_ms` a non-negative safe
integer of at most `max_s × 1000`. `cpu_probe` is exactly `{wall_us, cpu_us}`, two positive safe
integers. Anything else is 400 `bad_request`. Then, in order:

1. A job not placed on a Boat sandbox: 404 `job_unknown`.
2. A job settled as `lost`: 409 `sandbox_lost`.
3. A job settled by an earlier finish: the identical canonical body (`{outcome, run_ms}`, then
   `cpu_probe` if sent, in that order) returns the original 200 reply; any other body gives 409 `usage_conflict`. Settled any
   other way: 409 `job_settled`.
4. Otherwise settle on the broker clock (see [Boat placements](#boat-placements)) with reason
   `finished`, record `outcome`, `run_ms` and `cpu_probe` as untrusted facts, and rewrite the key
   file empty.

Success is **200** with exactly `{job_id, settled_vcpu_ms, released_vcpu_ms}`. Neither `run_ms` nor
`cpu_probe` affects the amount.

`cpu_probe` says how fast one core of the sandbox was: ck-motor times one fixed calculation once per
job, right before the command starts. `wall_us` is the elapsed time in microseconds, `cpu_us` the
processor time the calculation got. A smaller number means a faster core; a `wall_us` well above
`cpu_us` means that the core was busy with something else. A client leaves it out when it did not
measure, for example for a job that never started. A missing reading means "not measured", never
"fast". The reading comes from inside the sandbox, so the broker may use it only to decide whether it
books that sandbox again. Today the broker only records it: of 68 readings above 120,000 on 23 and 24
December 2026, only 4 were followed by another one on the same sandbox, so deleting it would mostly
throw away a good machine and its prepared checkout.
`test-vectors/runners/cpu-probe.json` records exact request and reply bytes.

### GET /v1/tenant

Success is **200** with exactly:

```text
{tenant_id, eligible, allowance, reserved_vcpu_ms, settled_vcpu_ms,
 running_jobs:[{job_id, host, vm, vcpus, max_s, reserved_vcpu_ms, last_elapsed_ms}],
 max_running_vcpus, max_running_mem_mib, credit_state}
```

`tenant_id` is `acct:<account>` for the authenticated account. `eligible` is a JSON boolean
for showing Remote Builds settings. It is true only when the operator has set a positive
lifetime allowance or `"unlimited"` and the broker has neither closed the account nor marked
it for erasure. A missing or zero allowance, a closure, and either stage of erasure (`erasing`
or `erased`) all give false. The reply does not say which condition applied.

An account that has spent or reserved its whole positive allowance remains eligible. The value
does not depend on host capacity, platform or access to overflow machines. It does not grant a lease, change
an existing job or change settings. The lease route still checks every new request.

Readers show the controls only on an explicit `true` for the current account and computer.
Treat an older reply without `eligible`, a failed read, a stale result or a tenant mismatch as
unknown. Do not start a job to test eligibility. The broker sends `Cache-Control: private, no-store`.

`allowance` is the JSON string `"unlimited"` or a JSON number, never a numeric string. A missing
allowance row means 0. `running_jobs` contains only reserved jobs, ordered by `job_id`. An account
with no state reads totals 0 and `running_jobs: []`. The route writes no D1 row or Durable Object
storage.

`max_running_vcpus` and `max_running_mem_mib` (MiB) are what the account's builds may take up at the
same time, so a client can say so before a build has to wait. Both are integers, or both are `null` when
the account has no limit. [Limit per account](#limit-per-account) says what counts. An older broker sends
neither member: treat that as unknown, not as "no limit".
`test-vectors/runners/account-limit.json` records the reply for an account with a limit and without one.

`credit_state` says whether an account that pays for its builds from its credit can start a new one now:

| Value | Meaning |
| --- | --- |
| `"ok"` | The account has credit. |
| `"out_of_credit"` | The credit is used up. New builds are refused 402 `no_credit` until there is credit again. |
| `"unknown"` | The credit couldn't be read just now, or the account isn't billed or isn't active. This doesn't mean that its credit is used up; ask again later. |
| `null` | The account isn't [paid from credit](#paid-from-credit), so credit doesn't matter for its builds. |

The state is read anew for each request, so right after a change it can be newer than what
`POST /v1/leases` goes by. An account without credit keeps `eligible: true` and `allowance: "unlimited"`:
it may use Remote Builds and just has no credit at the moment. An older broker doesn't send the member:
treat that as `"unknown"`. `test-vectors/runners/no-credit.json` records the reply with the first three values.

## Host authentication

Hosts are operator-enrolled with a raw 32-byte Ed25519 public key encoded as 64 lowercase hex
characters. Retired hosts still authenticate and settle existing jobs; they are excluded only
from new placement.

The registry's `role` is `placement` by default or `monitor`. A monitor has its own signing key
and may call only the metrics route. Heartbeat and usage return 401 `host_auth_failed` before
consuming a counter. Placement excludes monitors even if an older heartbeat remains stored.
An explicit-only hint naming a monitor refuses with 503 `no_capacity` rather than falling back.
A role is fixed for a host ID, including after retirement and re-registration. The CLI refuses
a role change before writing; use a new host ID instead. The lease path does not re-read the
role when it signs a replay or reattach token for a job already on that host.

Register monitors with `node workers/runners/scripts/operators.mjs register-host <host_id>
<public_key_hex> <platform> --role monitor`, without endpoint or SPKI arguments. Monitors open
no listener and are never dialled; `hosts.endpoint` and `hosts.endpoint_spki_sha256` are both
NULL for monitors. Placement registration defaults to `--role placement` and keeps the five
positional arguments `<host_id> <public_key_hex> <endpoint> <endpoint_spki_sha256> <platform>`;
both endpoint columns must be non-null. A table CHECK enforces those role-specific shapes.
Both forms print SQL by default and require `--execute` to write.

HTTP header names are case-insensitive. Values are exact:

| Header | Value |
| --- | --- |
| `CK-Host` | Must equal path `host_id` |
| `CK-Timestamp` | Unix milliseconds, `^[1-9][0-9]*$`, safe integer |
| `CK-Counter` | Positive safe integer, `^[1-9][0-9]*$`, strictly above the last accepted value |
| `CK-Signature` | 64-byte Ed25519 signature as 128 lowercase hex characters |

**Host startup rule:** seed the counter on start as `max(persisted + 1, unix_ms × 1000)`.
Counters may have gaps. Persist and advance them across requests; a retry after counter acceptance
must use a new value, even when the original request failed later checks.

Sign exactly the UTF-8 string below, with literal newlines and **no trailing newline**:

```text
ck-host-v1
POST
<pathname>
<lowercase hex sha256 of raw body bytes>
<CK-Timestamp>
<CK-Counter>
```

The pathname is as received, not percent-decoded. Timestamp and counter are the raw header
values. Signature verification precedes JSON parsing.

After routing, checks run in this order:

1. Invalid path-host grammar, any query string, missing/wrong Content-Type or an oversized body:
   400 `bad_request`, with no host state or counter write. For metrics only, an oversized
   body returns 413 with an empty body instead.
2. Malformed headers, a `CK-Host` mismatch, an unregistered host or a bad signature against its
   registered key: 401 `host_auth_failed`, with no counter write. Signing a request for host B
   with host A's key changes nothing on B. Retirement is not an authentication failure.
3. The broker accepts only a counter strictly above its last accepted counter. Replay or a
   non-increasing value is 401 `host_auth_failed` without change. The initial counter is 0;
   stored counters belong to the registry generation. Retirement followed by re-registration
   increments generation, so the new generation starts from 0 and can accept counter 1.
   A passing counter is persisted before the reply, together with the accepted report and any
   acknowledgements. A skew or schema refusal persists the counter but no body effects.
4. Timestamp skew greater than 60000 ms from the broker is 401 `host_auth_failed`; exactly
   60000 ms is accepted. A skew refusal consumes the counter but applies no body effects.
5. Schema and bounds are checked: invalid JSON or fields are 400 `bad_request`, with the
   counter consumed.
6. A failed downstream `TenantDO` write is 503 `unavailable`; retry with a new counter. The
   heartbeat's other jobs and its capacity snapshot are stored before that reply, so one account's
   failure never makes the host count as stale.

All authentication failures are exactly `{"error":"host_auth_failed"}`. Post-counter 4xx
outcomes never roll the counter back.

### POST /v1/hosts/{host_id}/metrics

Hosts, including monitor-only machines, push every 60 seconds using the same signature and
per-host counter as heartbeat and usage. The limit is 16 KiB of raw UTF-8 body bytes. Success is
204 with no body. Malformed JSON or schema returns 400 `bad_request` with `field`; authentication
failures are 401 `host_auth_failed`. Size is checked before authentication, schema after it.
The route never updates heartbeat, placement capacity, availability or admission state. Missing
metrics never prevents a placement host from receiving jobs.

The strict body has these members (nested objects are strict too); the tenant disk pair,
host/tenant `pressure` objects and monitor-only `hub` object are optional, additive members:

```json
{
  "at_ms": 1800000000000,
  "cpu": { "threads": 32, "busy_pct": 41, "load1": 12.4 },
  "mem": { "total_mib": 128000, "avail_mib": 22000 },
  "disks": [{ "mount": "/", "total_gib": 900, "free_gib": 310 }],
  "tenants": [{ "vm": "vm-1", "state": "ready", "vcpus": 30, "mem_mib": 106496,
    "slots_total": 90, "slots_used": 41, "jobs_running": 12, "recovery": null, "detail": null,
    "disk_free_gib": 80, "disk_total_gib": 600,
    "pressure": { "cpu_some": 2.34, "mem_some": 3.45, "mem_full": 0.12, "io_some": 5.67, "io_full": 0.89 } }],
  "runners": [{ "name": "direct", "state": "ready", "slots_total": 16, "slots_used": 3,
    "queued": 0, "oldest_wait_s": 0, "detail": null }],
  "pressure": { "cpu_some": 0.12, "mem_some": 1.23, "mem_full": 0, "io_some": 4.56, "io_full": 0.78 }
}
```

- `at_ms` is within 300000 ms of broker receive time, inclusive in both directions.
- For a registered `monitor` host, `cpu` and `mem` may each be null when host figures are not
  reported; `disks` may be empty. The `cpu`, `mem` and `disks` keys remain required, as do
  `tenants` and `runners`. A runners-only monitor sends `"cpu": null`, `"mem": null`, `"disks": []`
  and may send `"tenants": []`. Placement hosts must send CPU and memory objects; null returns
  400 `bad_request` with `field: "cpu"` or `field: "mem"`. The authenticated registry role,
  not a body member, controls this permission. Non-null CPU and memory objects remain strict.
- `cpu.busy_pct` is an integer 0..100; `cpu.load1` is a non-negative finite number with at most two
  decimal places, or null when the platform has no load average (for example, Windows). The
  `load1` key is required whenever `cpu` is non-null; Linux and macOS send a number. Decimal notation is allowed
  here and in `pressure`, unlike other routes. All other non-null numeric fields are
  non-negative safe integers. Exponent notation is not accepted.
- Optional `pressure` at the top level reports host-wide Linux pressure stall information (PSI)
  from `/proc/pressure/{cpu,memory,io}`. Optional `tenants[i].pressure` reports PSI from that tenant
  VM cgroup's `cpu.pressure`, `memory.pressure` and `io.pressure` files. Each object has exactly
  five required members: `cpu_some`, `mem_some`, `mem_full`, `io_some`, `io_full`, taken from the
  corresponding `some` or `full` line's kernel `avg10` percent. Each value is a finite number in
  0..100 inclusive, with at most two decimal places, using the same number grammar as `cpu.load1`
  (no exponent notation). Neither the object nor any member may be null; no extra members are
  allowed. Omit the key when PSI is unreadable or unsupported, for example on macOS or Windows.
  Host and tenant objects may be omitted independently, for both monitor and placement hosts;
  pushes omitting them keep the existing wire behavior. Invalid or missing members name their
  path in 400 `bad_request`, for example `pressure.mem_full` or `tenants[0].pressure.io_full`;
  extra members use the existing strict-object `field: "body"` refusal.
- Optional `hub` is accepted only from a registered `monitor`; a placement host sending it gets
  400 `bad_request` with `field: "hub"`. Its strict object has all five required members:
  `{ "meta_leader": true, "streams_total": 12, "streams_under_replicated": 0,
  "retry_count": 0, "retry_oldest_age_s": null }`. `meta_leader` is boolean; the three counts are
  non-negative safe integers. `retry_oldest_age_s` is null or a non-negative safe integer.
  Only `retry_oldest_age_s` may be null. Invalid or missing members name their path,
  for example `hub.retry_count`; extra members use the existing strict-object `field: "body"`.
  Omitting `hub` keeps the existing wire behavior. It contains no account ids, stream names or subjects.
  `meta_leader` means the node's private `/jsz` names a JetStream meta leader. The stream counts
  cover only streams reported by this node; `streams_under_replicated` counts R3 streams with
  fewer than three current replicas. Retry figures come from the provisioner's `.status` file.
- Each array has at most eight entries and may be empty. `mount` is 1..128 UTF-8 bytes with no
  Unicode control characters. `vm` matches `^[A-Za-z0-9._-]{1,64}$`.
- Tenant `state` is `ready`, `starting`, `recovering` or `stopped`. `recovery` must be null except
  for `recovering`, when it is `{ "step": string (1..64 characters), "since_ms": int, "attempts": int }`.
- Tenant `disk_free_gib` and `disk_total_gib` describe the guest filesystem, not the host's disks.
  Older hosts may omit both; otherwise both keys must be present, each a non-negative safe integer
  or null when unavailable. If both are non-null, free must not exceed total. A missing partner
  returns 400 with `field: "tenants[i].disk_free_gib"` or `"tenants[i].disk_total_gib"` naming the
  missing member; free above total names `"tenants[i].disk_free_gib"` (with the actual array index).
- Runner `name` matches `^[a-z0-9-]{1,32}$`; its `state` is `ready`, `draining`, `stopped` or `error`.
- Every `detail` is null or 1..200 UTF-8 bytes without Unicode control characters. It contains
  only host-generated errors or step names, never job or guest output. Do not include account,
  workspace, job or path data anywhere in metrics (the disk mount identifies a monitored filesystem).

The broker holds the latest canonical body with broker `received_at_ms` and mirrors each
`floor(received_at_ms / 300000) * 300000` bucket to D1 `host_metrics_5m` on the next accepted
heartbeat or measurement after the bucket closes.
The bounded Cron retention pass prunes it after 14 days. The bucket counts `samples`, retains maximum busy percentage and load, last busy
percentage and total memory, minimum available memory and disk free space, last total tenant
slots, and maximum summed tenant slots used and jobs running. Disk free space is the minimum
across the body's disks, or NULL with no disks; a bucket retains the minimum non-null sample.
Load retains the maximum non-null sample, or NULL when every sample in the bucket has null load.
CPU busy maxima and available-memory minima likewise ignore null samples and are NULL when
every sample lacks the corresponding figure. Last CPU busy percentage and total memory follow
the last accepted sample, including NULL. A monitor reporting null CPU/memory and no disks for
the entire bucket has NULL in every CPU/load, memory and disk column, not zero; tenant totals
and any reported PSI figures still roll up.
`last_body` is the last accepted body serialized in the schema's key order without whitespace.
The five `psi_{cpu_some,mem_some,mem_full,io_some,io_full}_max` columns retain the maximum
host PSI figure in the bucket; the five corresponding `tenant_psi_*_max` columns retain the
maximum across all tenants and samples in the bucket. These nullable columns ignore omitted
figures: a value wins over NULL and NULL never erases a value; all-omitted buckets and pre-existing
rows stay NULL. Individual tenant PSI figures, states, per-disk details and tenant guest disk
figures are available in `last_body`, not separate per-tenant rollup rows.

The nullable `hub_no_meta_leader`, `hub_under_replicated_max` and `hub_retry_age_s_max` columns
retain whether any hub sample lacked a meta leader (0/1), the maximum under-replicated stream
count, and the maximum non-null retry age. Omitted samples never erase a figure, and old or
all-omitted buckets remain NULL. `hosts.hub_metrics_seen_ms` records the first accepted hub push
on an active host, survives rollup retention, and is cleared when the host retires or re-registers.

`host_metrics_stale` is a live alert for an active placement host that is not explicit-only and whose
last accepted push is more than 10 minutes old. A host that has never pushed doesn't alert.

`hub_unhealthy` is a live alert for an active monitor host identified by that marker. With the
two newest buckets both within the last 15 minutes (inclusive), it fires when both contain a
sample without a meta leader, or both contain under-replicated streams. A retry age strictly
over 1,800 seconds in the newest bucket fires without a second bucket. An identified host whose
newest bucket is more than 10 minutes old also fires (`hub_metrics_stale`), including after
rollups are pruned. A future newest bucket is not used. The first new bucket failing the condition
clears the live alert; stored diagnostic marks do not latch it. Detail contains only host ids
and reasons (`no_meta_leader`, `under_replicated`, `retry_age`, `hub_metrics_stale`), never inventory.

The hub agent reports unreadable/malformed NATS monitoring as no meta leader and zero stream
counts; its HTTP deadline is five seconds. Unreadable CPU/memory become null and unreadable
mounts are omitted. Provisioner status is valid only with a non-future `updatedAtMs` no more than
60 seconds old. Missing status during the first 60 seconds before any valid read yields 0/null.
Otherwise missing, malformed or stale status retains the last valid retry count (zero without
one) and reports seconds since the last valid update, or agent start without one, taking the
maximum of that duration and the status file's own oldest retry age. This makes a stopped
provisioner eventually trip the retry-age alert rather than silently report healthy. Signing
or push failures log a fixed reason and retry on the next tick with a durably persisted counter.

`test-vectors/runners/host-metrics.json` pins accepted signed pushes with numeric and null load,
numeric and null tenant guest disks, the 413 boundary, and bad-enum, overlong-detail, stale-clock,
unpaired guest-disk and free-above-total refusals, produced by the real signer and parser. It also
includes a `metrics-vector` monitor with null CPU/memory and empty disks (204), and a
`metrics-vector-placement` placement host with null CPU (400 with `field: "cpu"`).
The original pushes without PSI remain byte-identical; additive cases cover host and tenant
`pressure` together (204), malformed tenant `io_full` (400 with
`field: "tenants[0].pressure.io_full"`) and an extra PSI member (400 with `field: "body"`).
An additive monitor push with `hub` returns 204; every earlier vector remains byte-identical.

### POST /v1/hosts/{host_id}/heartbeat

The exact body is:

```text
{free_vcpus, free_mem_mib, queued, warm:[{tenant, workspace_key_hash, vm, busy?}],
 running:[{job_id, state, elapsed_ms}], healthy, draining?, revoked_ack?:[job_id,…], accept_until_ms?,
 tenant_disk?:[{tenant, disk_free_gib, disk_total_gib}], closed_gone?:[subject,…], reservation_active?:true,
 reservation_until_ms?, metrics?}
```

Integers are non-negative safe integers. `healthy` is boolean. `warm` and `running` each have at
most 64 entries. `state` is exactly `reserved`, `admitted` or `started`. The heartbeat replaces
the host capacity snapshot, timestamped at broker receive time and stored before acknowledgement.
The stored snapshot remains usable after the placement object wakes, subject to the usual 60-second
freshness limit.
`queued` is stored but does not
affect placement.

The broker refuses members outside the list above.

A placement host can include `metrics` at most once per minute instead of sending a separate
[`/metrics` request](#post-v1hostshost_idmetrics) for that sample. The member is the same JSON
object and uses the same placement-host schema and limits, including 16 KiB for the UTF-8 bytes
of the value and the five-minute limit on `at_ms`. The heartbeat signature covers the member;
it has no signature, timestamp header or counter of its own. A syntactically valid JSON value
that fails metrics validation is dropped and counted in the broker's logs. It changes neither
the heartbeat's status nor its reply body. The whole heartbeat body, with or without
the member, may have 65,536 bytes; a larger one is refused with 400 `bad_request`, `field: "body"`. `test-vectors/runners/heartbeat-metrics.json` records exact signed
samples. Enable the member only on a broker that accepts it.

Only a `macos-arm64` host sends `reservation_active: true`, from the **request** for a
whole-machine GitHub build reservation through its grant. While waiting for running jobs to
finish, it sends `accept_until_ms` and the actual free capacity, which can be zero. Once the
reservation is granted, it omits `accept_until_ms` and reports zero free vCPUs and zero free
memory. It omits the flag after release, cancellation or expiry and for ordinary maintenance.
A value other than `true`, nonzero free capacity with the flag but no bound, or use on another
platform returns 400 `bad_request` with `field: "reservation_active"`. The reply to a valid
heartbeat never echoes this flag.

This is an alert signal, not a drain or a broker queue reservation. It does not change placement,
job accounting or the meaning of either drain field. The first accepted heartbeat with the flag
starts the reservation clock. Waiting time counts toward the three-hour warning. Granting the
reservation does not restart the clock. Only a newer accepted heartbeat without the flag or a new
host generation resets it. A full maintenance drain still sends `draining: true` even during a
reservation. Enable the sender only after the broker accepts the flag; stop sending it
before reverting to a broker that does not. See `test-vectors/runners/host-reservation.json`.

The optional member `reservation_until_ms`, a non-negative safe integer in Unix milliseconds on the
broker's clock, is the latest end of the whole reservation. It may accompany `reservation_active: true`
from the request on, and is not the end of the wait for running jobs, which is `accept_until_ms`.
Without `reservation_active`, or with another value, the broker returns 400 `bad_request` with
`field: "reservation_until_ms"`. The latest accepted heartbeat replaces it. It changes neither
placement nor alerts: the broker only passes it on to waiting jobs as
[`reserved_until_ms`](#error-catalog). A broker that does not know the member refuses the whole
heartbeat, so send it only after the broker accepts it. See `test-vectors/runners/queue-place.json`.

The optional member `draining` is boolean; absent and `false` mean the same. Only the latest
accepted snapshot stored by PlacementDO controls draining: a delayed older heartbeat cannot set
or clear it. The next accepted heartbeat that omits `draining` or sends `false` clears the drain.
While that snapshot has `draining: true`, fleet placement treats the host as absent, including
warm affinity, and ordinary Boat spill proceeds normally. A lease whose `placement_hint.host`
names the draining host is a canary: the hint is binding, exactly as for `explicit_only`. It can
use that host, including a cold VM, but waits if the host is full or otherwise unavailable; it
never falls back to another host or Boat. Draining hosts still count for the registry's
`no_host_fits` ceiling check (both maxima) because draining is temporary. A job only a draining
host can fit receives retryable `no_capacity` with `Retry-After`, not `no_host_fits` (and may
spill when allowed). The independent operator `explicit_only` override is unchanged.

The optional member `accept_until_ms` is a non-negative safe integer on the broker's clock
(Unix milliseconds). Member-level validation reports 400 `bad_request` with
`field: "accept_until_ms"`. As for other heartbeat members, numeric spellings refused by the
strict JSON reader (including fractional or unsafe literals) report `field: "body"` instead.
Only the latest accepted snapshot controls the bound; omitting the member removes it. Absent means
no bound, and `draining: true` takes precedence when both members are present.

A bounded host accepts ordinary placement only when
`now_ms + timeout_s × 1000 + 300000 ≤ accept_until_ms`. Placement uses the lease's requested
`timeout_s`, not its later budget-capped `max_s`; replacements use the stored job's already-fixed
`max_s` instead. The 300 s slack is the run token's full life, because admission may occur any
time before expiry. For a lease that fits, capacity, warm and
busy-checkout tiers are unchanged. A lease that does not fit treats the host exactly as draining:
no selection or warm affinity, ordinary spill where allowed, and retryable 503 `no_capacity`
(with `Retry-After`) when no other host is available. A `placement_hint.host` naming that host
is still a binding canary exception, even for a cold VM, with no fallback to another host or Boat.
The bound never affects the registry's `no_host_fits` ceiling check: a temporary bound cannot
make a job never fit. The host must also refuse at admission a token whose job could run past
its own bound, even if broker placement allowed it.

The optional final member `tenant_disk` reports tenant-VM disk samples. It is an array of at most
64 entries, each exactly `{tenant, disk_free_gib, disk_total_gib}`, with no duplicate tenant.
`tenant` uses the same `acct:<account ULID>` subject and validation as a `warm` entry.
Both disk values are non-negative safe integers in GiB, `disk_total_gib > 0`, and
`disk_free_gib ≤ disk_total_gib`. A host computes each by rounding its byte count down to whole
GiB (bytes / 2^30, floored), which keeps free at or below total. Malformed arrays and duplicate tenants report 400 `bad_request`
with `field: "tenant_disk"`; malformed members name `tenant_disk.tenant`,
`tenant_disk.disk_free_gib` or `tenant_disk.disk_total_gib`. A free value above total names
`tenant_disk.disk_free_gib`. Unknown keys and numeric spellings refused by the strict JSON reader
still name `body`, as for other heartbeat members.

Only the latest accepted snapshot supplies disk samples; omitting the array or a tenant's entry
removes that tenant's disk constraint. A host **must omit** a tenant's entry when its latest guest
sample is older than 60 seconds, so stale readings never steer placement. Missing entries cover
hosts without that tenant VM yet, older host builds and stale samples, and impose no disk rule.

For a cold placement for tenant T, the broker skips a host with T's sample below 20% free only
when another host that the job can be placed on now has either
at least 20% free for T or no entry for T. The comparison is exact integer arithmetic:
`disk_free_gib × 100 < 20 × disk_total_gib`; exactly 20% passes. With no such fitting alternative,
the broker ignores disk and places as before. Warm or affinity matches for this tenant and
workspace have **no disk rule**, even below 20%. Binding explicit-only, draining or bounded-host
placement hints also ignore disk. Disk is an extra predicate after the other checks, not a sort
key; the existing placement tiers and free-capacity ordering remain unchanged. A busy host can sit
just above its runner's 10% floor: that floor and admission-time eviction are the real guard.
Disk is not accounted in the in-flight ledger.

Disk alone never causes `no_capacity` or `no_host_fits`, never changes the registry ceiling, and
does not cause spill. The `disk` host-placement refusal counter counts only hosts actually skipped
for disk on leases that were then placed elsewhere. Unlike the other refusal reasons, these
disk-only observations are recorded on successful placements; non-disk counter behavior is unchanged.

`warm` lists the tenant workspaces the host holds **now**, after eviction, most-recent first. A
host holding more than 64 reports only the 64 most recent workspaces.

Each warm entry may include the boolean `busy`: `true` while a lease for that tenant and workspace
is `admitted` or `started` on the host. Absent means `false`. A non-boolean is 400 `bad_request`
with `field: "warm.busy"`; other unknown entry members remain refused. The exact body bytes,
including `busy` when sent, are covered by the existing host signature. The counter replay rule
is unchanged: an authenticated malformed body consumes its counter too.

For the same tenant and `workspace_key_hash`, placement prefers warm-idle hosts, then other
fitting hosts that are not busy. A host on which the workspace is busy is never chosen, with
or without a binding hint. A workspace is busy on a host, not everywhere, and each host serves one
platform, so jobs of one workspace for different platforms never wait for each other. When hosts
fit the job and every one of them is busy for its workspace, the lease is not placed: it is
offered to Boat under the ordinary spill rules, and otherwise refused 503 `no_capacity` with
`reason: "workspace_busy"`.

Within each tier the existing order is most effective free vCPUs, then most effective free memory,
then bytewise host id; a matching non-binding warm hint still wins within the warm-idle tier.
A matching entry with `busy: true` makes the workspace busy on the whole
host, even if another entry for that workspace says false. The broker also treats a workspace
as busy while its live in-flight ledger entry holds the same tenant and workspace on that host,
including before the first heartbeat reports it and while it reports `reserved`. A reported
reservation still intends to run that checkout, so its ledger entry keeps the workspace busy
even if the warm entry says false or omits `busy`. Admission removes the ledger entry; the host's
`busy` flag then carries the state. Older entries without workspace identity still hold capacity
but do not mark any workspace busy. Binding hints to explicit-only or draining hosts still
restrict placement to that host, and `avoid_host`
still excludes its host unconditionally.

`free_vcpus` and `free_mem_mib` answer one question for placement: can this host take one more job
of a given size now? The broker places a lease on a host only if `free_vcpus ≥ vcpus` and
`free_mem_mib ≥ effective memory`, after the ledger's subtraction, and each known per-job ceiling
also fits the request. It reads free capacity for nothing else: billing, `no_host_fits`
and pricing use the registry ceilings and the usage reports instead. A host reports them for the
machine that runs its jobs:

- `free_vcpus` is the tenant's admission capacity in lease vcpus: its budget (`max_weight`, or
  `vcpu_ceiling` when that is unset) minus the requested `vcpus` of every lease the host counts. A
  lease counts while it is reserved, admitted or started and within its maximum duration. It is 0
  while the tenant's wake is pending or its start was refused, and 0 while the host refuses new
  work for lack of storage.
- `free_mem_mib` is the memory available to the tenant machine that runs jobs, not to the host:
  the tenant guest's available memory as its runner reports it, floored to MiB, minus the host's
  configured tenant memory reserve (rounded up to MiB), minus the `mem_mib` of every lease the host
  lists `reserved`, and 0 if that would be negative. A host without a valid capacity configuration
  reports 0. A stopped or suspended tenant uses its full RAM in place of the guest sample, so the
  lease that wakes it can be placed. A running tenant without a fresh sample (older than 30,000 ms,
  or a failed probe) reports 0.
- A host with several tenants reports, for each field independently, the maximum over its tenants.

In both host modes, `free_mem_mib` accounts for every job the heartbeat lists, by debit before it
runs or by measurement after. The broker holds memory only for placed jobs the host does not list
yet. It subtracts each placed job's vCPUs and memory from that host's reported free capacity until
the host's latest accepted snapshot lists it in `running` in any state (`reserved`, `admitted` or
`started`). It compares the resulting capacity (see the in-flight ledger under
[Placement, deadlines and metering](#placement-deadlines-and-metering)), so several leases placed
within one heartbeat interval don't all pass against the same values. Bookings and returns of room
are durable before the broker answers, together with the capacity snapshot they apply to.
When the in-flight ledger is full it refuses new bookings with retryable `no_capacity` rather than
discarding live holds. The figures are still a
snapshot, not a lock: the host's own admission is the real limit, and a lease it can't take is
refused before Run with a fast `hosted_host_full`, which clients retry like `no_capacity`.

#### Hosts in per-job mode

A host may run each job in its own VM instead of one tenant VM. The heartbeat's wire shape is the
same; only the meaning of the capacity, disk and warm members changes, and the broker reads them
the same way. A host in tenant-VM mode keeps the meanings above. In per-job mode:

- `free_vcpus` is the host's lease budget minus the requested `vcpus` of every VM it counts: job
  VMs, and also its own cache-fill and disk-recovery VMs. It is 0 while the host refuses new work
  for lack of storage.
- `free_mem_mib` is the host's real available memory, floored to MiB, minus its configured reserve
  (rounded up to MiB), minus each listed job's memory debit (its `mem_mib` plus the host's boot
  reserve) until its VM's runner has started, including jobs queued behind a busy workspace disk.
  The same debit applies to the host's own cache-fill and recovery VMs until their runners start.
  The figure is 0 if that would be negative. A running VM uses host memory only as its guest touches
  it, so the host deliberately overcommits job memory limits, as one shared tenant VM does. The host
  enforces this itself: its admission uses the same figure, it reclaims memory first from the VMs
  furthest over their stated memory, and a VM that cannot give memory back is stopped and reported
  with `oom_kill: "host_pressure"`.
- `tenant_disk` is omitted, since disk space is held per workspace disk. Placement then applies
  no disk rule to the host, and the storage refusal in `free_vcpus` is the guard.
- `warm` lists the workspace disks on the host, one per tenant and `workspace_key_hash`. `vm` is
  the disk's opaque id, which matches the warm `vm` grammar. `busy` is `true` while the disk is
  attached to a running job's VM or held for recovery. Busy disks are always listed first, then
  idle disks by most recent use, at most 64 in total, so a workspace in use never looks free.
- A run token whose `placement.vm` names a disk bound to the token's `sub` and
  `workspace_key_hash` uses that disk. If the disk is busy, the job is admitted and queued behind
  the job using it, as in tenant-VM mode. A `placement.vm` that names no such disk gets a fresh
  disk; a host never attaches another workspace's disk because of a token or hint.

Registered ceilings, the revocation fence, the usage report and the `mem_burst_mib` claim are the
same in both modes.

Running entries are processed in order. A report names a job only by its `job_id`; the broker knows its account from the
booking ([whose build it is](runners.md#how-builds-are-stored)). If it can't find out whether it knows a job, the whole
heartbeat is refused with 503 `unavailable`, and no job is listed as ignored. An unknown, claim-only or other-host job is listed in
`ignored` without failing siblings or writing `TenantDO` storage. That includes a job
[replaced](#post-v1leasesjob_idreplace) away from this host. A host must stop a job its reply
lists in `ignored`, and must never admit it. A job placed on this host that the broker settled
without this host's usage report (settle reason `host_lost` or `released`) is listed in `ignored`.
The existing rule then applies: the host stops it and never admits it. This is about the run alone:
`ignored` doesn't end an attach to the job's output, and the host keeps a finished job's output for its
24 hours and replays it to an [`attach` token](#post-v1leasesjob_idreattach) as before. A job settled by this
host's own usage report is not listed and has no effect. For a reserved job on this host the broker
keeps `last_elapsed_ms = max(last_elapsed_ms, min(elapsed_ms, max_s × 1000))` until settlement, even
if the build disappears from the running list. States `admitted` and
`started` permanently mark it admitted; later `reserved` does not clear that flag. Both can move the job's
[deadline](#placement-deadlines-and-metering). Send a job as `admitted` with `elapsed_ms` 0 until its command starts. Admission prevents
lease re-request and replace, but not reattach.

Success is **200**. With `HOST_REVOKE_FENCE` off, when the host's stored latest snapshot after this heartbeat is draining, the
reply is exactly `{"ignored":[<job_id>…],"closed_subjects":[<subject>…],"draining":true}`, in that
member order. Otherwise it is exactly `{"ignored":[<job_id>…],"closed_subjects":[<subject>…]}`,
including hosts that never send the field. The switches below add `deadlines` and `revoked`. A host waits for the `draining: true` echo before
waiting for its existing leases to finish. `ignored` lists strings in entry order.

`closed_subjects` lists open erasure orders first, whether or not the heartbeat names the
subjects. These are sorted by when their order opened, oldest first, then by subject. It then
lists the other closed subjects among the `warm` entries and the accounts of the `running` jobs that the
broker knows (including jobs in `ignored`), sorted by subject. Disk samples do not add subjects
to that second group. The result has no duplicates and is capped at 1,024 entries; without an
open order, the reply is unchanged. The array is empty when there is nothing to report.

For each listed subject the host deletes that tenant's data (its VM disks, warm state, cached
workspaces and kept output) as soon as the subject has no open lease and no open connection. A
connection counts for at most an hour after its job ended, so that a client that never hangs up
can't hold the deletion back. Nothing is kept for a later fetch, because the broker gives no new
`attach` token for a finished job of a closed account. A host treats a removal that is still open
24 hours after it first saw the subject listed as an error; the longest run has ended long before
that. Do not admit new runs for a closed subject. Existing runs finish, and Attach works for them
until they end. Closure is permanent. A valid heartbeat from a retired host still updates elapsed
time and snapshots.

#### Account erasure in heartbeats

`closed_gone`, if present, is an array of at most 1,024 `acct:<ULID>` or `org:<ULID>` strings
in strictly increasing lexical order, with no duplicates. An invalid array or member returns
400 `bad_request` with `field: "closed_gone"`. The member is included in the signed request
body, not in the host snapshot or reply. Omitting it makes no erasure confirmation.

Only report subjects from the last reply's `closed_subjects` that the server holds nothing for:
no checkout disk awaiting confirmed removal, no warm copy, and no execution still running. A
server that never held the subject can report it immediately after seeing it listed. Keep the
last reply's list in memory only, so the first heartbeat after a restart sends no `closed_gone`.
The next heartbeat can send it. Report a subject in every heartbeat while it is still listed and
the server holds nothing for it: the member describes a state, and the broker may not count the
first report.

The broker accepts a confirmation only in a heartbeat from an active server, for an open
order, that arrives more than 60 seconds after the subject's last run token expires. The 60
seconds are the clock difference host authentication allows, so the token has expired on the
server's clock as well. An earlier confirmation is ignored, not refused. Once accepted it is final for that
server ID, even across a restart or re-registration. Before confirming erasure, the broker
needs a recorded answer from every placement server that is not marked wiped, including any
registered while the order is open. Retirement by itself does not count as an answer. Return
the server to service so it can answer, or [record the wipe](runners.md#record-a-retired-host-wipe).
Monitor-only hosts do not owe an answer. Once the order is done, the broker stops announcing it
to every server and removes its saved answers. Ordinary closure replies still apply.

The broker filters erasing and erased subjects from stored `warm` and `tenant_disk` lists. If a
heartbeat read the account's state before cleanup but arrives at storage after cleanup, both
lists are discarded, not just entries for the deleted account. Capacity, running jobs and
draining are unchanged; placement can be cold until the next heartbeat.

#### Host revocation fence

`revoked_ack` is optional, with **at most 256 distinct job-id strings** in the usual lowercase
UUIDv7 grammar. A non-array, excess length or duplicate is 400 `bad_request` with
`field: "revoked_ack"`; an invalid member is 400 `bad_request` with
`field: "revoked_ack.job_id"`. It is authenticated and signed as part of the exact body bytes,
and accepted and ignored with the switch off. With the switch off every heartbeat reply is
byte-identical to the reply without this field, including omission of `revoked`.

<a id="confirmed-deadlines"></a>**Confirmed deadlines.** With the broker's `HEARTBEAT_DEADLINES` switch on, a
successful reply names the [deadline](#placement-deadlines-and-metering) of each job that the host has taken, so
that a host doesn't end a run earlier than the broker expects its report:

```text
{"ignored":[],"closed_subjects":[],"deadlines":[{"job_id":"…","until_ms":"1800000300000"}],"revoked":[]}
```

- `until_ms` is the deadline that the broker has stored, as a **canonical decimal string of Unix milliseconds** on the
  broker's clock. From then on the broker may settle the job as lost, so the time for the usage report has to come off it.
- There is one entry for each job that this same heartbeat lists as `admitted` or `started`, in the order of
  `running`. A `reserved` job has none, nor has one that is settled, on another host by now, listed twice, or named in
  `ignored` or `revoked` of the same reply.
- For one job on one host the value never goes back. It can be older than the stored one, but never later.
- **A missing entry says nothing, and so does a missing member.** The host keeps the latest value it has had for the job.
  The member is left out when it would be empty and while the switch is off.
- The first heartbeat that says `started` gets the final value in its reply.
- A deadline that was stored stays valid if the broker goes back to an earlier version, which only stops confirming
  new ones.

The member stands after `draining` and before `revoked`. `test-vectors/runners/heartbeat-deadlines.json` has the
signed exchanges of a job with a long upload and a run of 12 seconds, and one with the switch off.

With `HOST_REVOKE_FENCE=true`, every successful heartbeat reply appends **`revoked`** as its
last member, including an empty array when none is pending:

```text
{"ignored":[],"closed_subjects":[],"revoked":[{"job_id":"…","until_ms":"1800000300000"}]}
```

Each entry names a job released on this host, or being replaced away from it, **whether or not
the host ever reported it**. `until_ms` is the old run token's expiry as a **canonical decimal
string of Unix milliseconds**. The list contains at most **256** entries, oldest expiry first,
then bytewise job id for ties. An entry remains eligible on every reply until this host acks it
or broker time reaches `until_ms`; the cap pages a backlog as earlier entries leave.
The broker uses an indexed, bounded pending queue, not a scan of job history.

A revocation fence is also satisfied without an ack when **broker time is strictly greater than
`until_ms` and the host's latest stored heartbeat is fresh, is for its current registry
generation, was received by the broker strictly after `until_ms`, and does not list the job in
`running`**. Fresh means within the 60-second placement window. Both time comparisons use
broker time, not the host's signed timestamp; a heartbeat received exactly at expiry is not
enough. After expiry the host cannot admit a new run, and any earlier admission must still be
reported until stopped. Expiry alone is not proof that a live run stopped. This alternative
proof bounds waiting for a fresh host that never acks; it does not change reply lifetime:
`revoked` entries still leave the reply at `until_ms`.

For each listed job the host **must durably record a tombstone that prevents admission through
`until_ms`, and must cancel any admitted/live run before acknowledging**. An ack means
**durable and stopped**, not merely received. The host keeps at least 256 tombstones and must
not evict an unexpired tombstone after acking it. It sends the job id in `revoked_ack` only when
no run of that job is live on it. Acks are durable per job and host and idempotent; unknown acks
are ignored, never remembered in advance of a revocation. Running reports in the same heartbeat
are applied before its acks, so an admission reported before cancellation still cancels a pending
release and is billed. Stopping a run does not replace the normal usage report.

Rollout order is mandatory: **(1) deploy broker acceptance of `revoked_ack` with
`HOST_REVOKE_FENCE=false`; (2) deploy hosts that durably stop and ack, and ck-motor that retries
`replace_pending` on replace and lease re-request; (3) enable the broker switch**. Disabling it
restores the old behavior and the old host-lost/unbilled gaps; accepting acks remains enabled.
`test-vectors/runners/host-revoke-fence-off.json` and `host-revoke-fence-on.json` pin both switch
states, signed ack bodies, pending retries, release revocation and the 256-entry reply cap.

### POST /v1/hosts/{host_id}/usage

The exact body, also its canonical hash order, is:

```text
{job_id, vcpus, started_at_ms, ended_at_ms, mem_peak_mib, egress_bytes, outcome[, mem_working_peak_mib][, mem_over_mib_ms][, oom_kill]}
```

`vcpus` is 1–64. Times are non-negative safe integers; `ended_at_ms ≥ started_at_ms`.
`mem_peak_mib` and `egress_bytes` are non-negative safe integers or null when not attributable.
`mem_peak_mib` remains the job's peak memory including file cache. The optional
`mem_working_peak_mib` is the job's real working-set peak in MiB: anonymous + shmem + kernel
memory, sampled from the job cgroup's `memory.stat`, excluding file cache. It is a non-negative
safe integer or null when not attributable, and older hosts may omit it. When present it is
appended after `outcome` in the canonical hash order, including an explicit null; omission keeps
the original hash bytes. Changing, adding or removing the member on a replay is a
409 `usage_conflict`.

The optional `mem_over_mib_ms` is the integral over time of the job's working set above its
stated `mem_mib` (not above `mem_mib + mem_burst_mib`), in MiB·ms, sampled like
`mem_working_peak_mib`. It is a non-negative safe integer, or null when not attributable, with the
same omission/null grammar as `mem_working_peak_mib`. A host sends it only for a job whose token
carried `mem_burst_mib` and omits it otherwise, rather than sending 0. File cache never counts
towards the working set or this integral.

When the token carries `mem_burst_mib`, the host enforces `mem_mib + mem_burst_mib` as the job's
memory limit; otherwise the limit is `mem_mib`. The optional `oom_kill` names why a job was
killed for memory, and is exactly one of:

- `"job_limit"`: the job exceeded its own enforced limit (with burst, it hit the burst cap);
- `"host_pressure"`: the host's watcher stopped it because the VM was short of memory;
- `"host_oom"`: the host or VM kernel killed it outside the job's own limit.

Null and every other value are refused with 400 `bad_request`, `field: "oom_kill"`. Both new members enter the canonical usage hash only
when present, after the optional working peak and in the order shown above; an explicit null
overage enters the hash. Omission of both preserves every existing report's hash and reply bytes.
Changing, adding or removing either member for the same job is 409 `usage_conflict`; an identical
resend returns the stored reply. Both are stored in the tenant job record and in the D1 view
[`builds`](runners.md#how-builds-are-stored) under the same names.

`outcome` is exactly `exit`, `signal`, `timeout`, `cancelled` or
`lost`. Outcome, OOM cause and memory/egress measurements are audit-only: billing remains vCPU-ms
only. The host must cap its own report
at `max_s` (`ended_at_ms − started_at_ms ≤ max_s × 1000`); independently the broker caps
settlement at the reservation even if the host over-reports.

After authentication and schema checks, precedence is:

1. Unknown, claim-only or other-host job: 404 `job_unknown`. The broker finds the job's account as for a
   [heartbeat](runners.md#how-builds-are-stored). The signing host's counter is
   consumed; the job's host and totals are unchanged. A job [replaced](#post-v1leasesjob_idreplace)
   away from the signing host is instead 409 `job_conflict`, with the same effect: that host
   must not have run it, and its report is never billed.
2. Settled job: after a host-lost or release settlement, 409 `job_settled`. After a reported
   settlement, an identical canonical usage hash returns the original 200 reply; any other body gives 409
   `usage_conflict`. These replies do not settle again.
3. Reserved job whose `vcpus` differs from the lease: 400 `bad_request`; it stays reserved.
4. Settle `S = min(leased_vcpus × (ended_at_ms − started_at_ms), reserved_vcpu_ms)` and release
   `reserved_vcpu_ms − S`. Zero duration settles 0 and releases the full reservation.

Success is **200** with exactly:

```text
{job_id, settled_vcpu_ms, released_vcpu_ms}
```

A repeated authenticated report needs a new `CK-Counter` even when its canonical body is
identical: authentication consumes the counter before settlement idempotency is checked.

Once the broker has acknowledged a usage report and the job's token has expired, hosts need not keep the job's records, because the broker holds the billing record.

## Placement, deadlines and metering

Selectable hosts have role `placement`, are active, platform-matching, healthy, no more than 60000 ms since heartbeat,
have a snapshot for their current registry generation, and have sufficient **effective** free
vCPUs and memory (below). Explicit-only hosts are excluded unless named by the binding hint
described under [POST /v1/leases](#post-v1leases); a binding hint restricts every selection step
to that one host. Selectable hosts are ordered by most effective free vCPUs, then most effective
free memory, then bytewise host id. Apply the heartbeat section's workspace-busy tiers: warm-idle,
then other idle. Prefer a matching warm hint within the warm-idle
tier; otherwise use the first host in its tier with its bytewise lowest matching VM id, or
`vm: null` without a warm match. The same rule applies when `/replace` looks for another host:
a busy host is not a choice, and a replace that finds no other host answers as it does when no
host fits. `repo_hash`, `net` and `queued` do not affect placement on registered hosts.

**In-flight ledger.** A heartbeat's free figures don't count a job placed on the host since that
sample. So that a burst of placements inside one heartbeat interval spreads over hosts instead of
filling one, the placement object keeps a ledger: when it answers a placement a lease will use
(a new lease, or a replace) with host H, it records
`{job_id, host: H, tenant, workspace_key_hash, vcpus, mem_mib}` in the
same storage transaction as the decision. A host's effective free vCPUs and memory are its last
accepted heartbeat's `free_vcpus` and `free_mem_mib` minus the resources its live entries still
hold. A job listed in that host's latest accepted `running` list in any state (`reserved`,
`admitted` or `started`) no longer holds vCPUs or memory: the host already accounts for both.
A job not reported by that host still holds both resources. The fit check and ordering both use
these effective figures. An entry is removed on any of these events (the 1024-entry cap below can also evict one):

- on the first heartbeat from H whose `running` list shows the job `admitted` or `started`, the
  point from which the heartbeat's workspace busy flag takes over. A heartbeat that shows the job
  `reserved` keeps the entry for its workspace busy mark and clears its absence evidence;
- after two consecutive counted absences from H's accepted, strictly newer snapshots at the same
  host generation. Each entry durably records the broker-time origin of its unobserved episode,
  absence count and host generation. New placements start the episode at creation; an absence
  counts only when the snapshot's `received_at_ms` is at least 10,000 ms after that origin.
  Presence in any state clears the count and the origin, so the next absence starts a new grace
  period. A host-generation change or a broker outage resets the evidence; legacy entries without it initialize at
  their first accepted snapshot, never at time zero. Stale, older, duplicate and other-generation
  snapshots cannot add to the streak. Reconciliation and snapshot acceptance are one transaction;
- when the job settles (usage report or alarm), is released, or is replaced away from H, and
  when the lease that asked for the placement doesn't commit it (the job already existed, or the
  budget ran out while the token was signed);
- when the job's latest run token expires without such a heartbeat: a host refuses an expired
  token, so the job can no longer be admitted. When a re-signed run token's refresh reaches the
  placement object, it extends an existing entry's expiry without changing its absence origin or
  count. It recreates a missing entry only when the latest accepted heartbeat lists the job
  `reserved`, since that job still needs a workspace busy mark; no fit check is needed for this host-held
  reservation. A job absent from that snapshot gets no new hold. Admission or a committed entry
  for another host still suppresses refresh as before.

Absence release does not revoke a run token: the tenant object can still issue tokens for the stored
placement, until the job is released. If extending a hold fails, a lease re-request instead gets retryable `no_capacity`; the
client retries with the same `job_id`. The host's own admission checks are the safety boundary.
A token without a ledger hold may incur a host-side refusal, but cannot bypass host admission.

Consistency: placement decisions and ledger writes are serialized in the one placement object and
survive its eviction. Releases on settlement, release and replace, and extensions on re-sign, are
sent by the job's tenant object after its own state change commits. A failed message is logged. A
confirmation whose placement entry is already absent is ignored, so a delayed confirmation cannot
remove the newer placement's hold. A delayed refresh for an old host is ignored while a committed
hold for another host remains. A lost release leaves an entry until admission, absence reconciliation
or its stored expiry, so its host can look fuller than it is for up to
300 seconds. A lost refresh can leave an entry expiring before the newest token does, so that host
can look freer than it is. The ledger holds at most 1024 entries: before inserting into a full
ledger, the broker drops the existing entry with the earliest expiry. Effective figures are
estimates, not a lock: the host's own admission remains the real limit.

Capacity snapshots do not lock hosts or VMs.

**Waiter reservation.** Each request is placed on its own, so when memory frees in small pieces, a
large request can keep losing to smaller ones. To bound that, the placement object remembers
requests it had to refuse and reserves a host for the one that has waited longest.

- *Waiter.* A request without a binding hint that is refused 503 `no_capacity` becomes a waiter
  while some host *could serve* it: a host that passes the lasting checks, which are role, status,
  platform, `explicit_only`, the account list, `avoid_host`, `exclude_hosts` and the job ceilings
  `max_job_vcpus` and `max_job_mem_mib`. Draining, the drain bound, a failed health check, a silent
  host and an old generation don't matter here, so a waiter keeps its age while every host is in
  maintenance. The placement object stores
  `{job_id, platform, vcpus, mem_mib, first_refused_ms, last_seen_ms, next_ask_ms}`. A retry of the same
  `job_id` refreshes `last_seen_ms` and keeps `first_refused_ms`. The record is removed when the
  job is placed or [released](#post-v1leasesjob_idrelease), or when 100 seconds pass with no retry; with a
  `queue_key` a placed or released one stays for 30 minutes (see "Queue key"). Time in which the broker
  could not be reached doesn't count as silence, neither here nor for the 35 seconds below: it is counted
  from the first contact after the outage. After a crash or deploy, up to eight seconds of ordinary
  waiting activity can be lost. A job that had only just joined may start at a new age; a saved age,
  an acknowledged `first`, or an age already handed to another job is not lost. At most 1,024 waiters
  are kept, placed records of a `queue_key` included. When the queue is full, the account that holds the
  most records loses the one with the oldest `last_seen_ms`, so no account can push the others
  out. If several hold the most, the asking account gives one up if it is among them, otherwise
  the oldest `last_seen_ms` decides. Without a `queue_key`, a
  client that books again under a new `job_id` starts a new waiter.
- *Workspace-busy requests.* A request refused with `reason: "workspace_busy"` is not a
  waiter, because it could use none of the room there is. Its age counts all the same: the job keeps the
  record of its identity (`job_id`, or `(tenant, queue_key)`), with its `first_refused_ms` and its mark as
  first of its project, or gets a record if this is its first refusal. But it is no waiter until it asks
  again and is no longer refused for this reason. Meanwhile a reservation it held has ended, it gets no other and
  no kept room, "Older waiters first" leaves no room to it, and it counts neither as a job ahead nor for
  the retry wait. The request that finds its workspace free, or no host with room, makes it a waiter
  again, with its old age, before a host is chosen to reserve. The record is still removed after 100 seconds
  with no retry, and on release.
- *Reservation.* A host is *eligible* for a waiter when it could serve it and is also healthy,
  heard from within 60 seconds, on its current generation, not draining and within its drain
  bound. When a platform has no reservation, its oldest waiter (lowest `first_refused_ms`, then
  bytewise `job_id`) that has waited at least 120,000 ms and has an eligible host reserves one.
  Older waiters with no eligible host are skipped and keep their age. The chosen host has the
  smallest memory shortfall (`mem_mib` minus effective free memory, floored at 0), then the
  smallest vCPU shortfall, then the bytewise lowest host id.
  A platform has at most one reservation at a time. The placement object checks this whenever it
  answers a placement, in the same transaction.
- *Effect.* While a host is reserved, only its waiter may be placed there. Every other request
  skips that host as if it lacked capacity, so it goes to another host, spills to Boat when
  `allow_spill` permits, or gets 503 `no_capacity` as today. No new refusal code reaches clients.
  The waiter is placed by the normal rules: on the reserved host once that host's effective free
  figures cover it, or on any other host that fits it first.
- *Older waiters first.* A reservation covers one host of a platform. On its other hosts, freed room also
  goes by age, even when a younger job asks before the older ones. The placement object stores for each
  refused waiter when it was told to ask again. When a job fits a host, the older waiters of the platform
  that are due within 3 seconds, before or after now, are looked at in order of age. Each one that could
  be placed on that host now, by the checks of "Could be placed" below, counts as if it already had been.
  The job is placed there only if it fits what is left and shares no workspace with one of them. Otherwise
  it skips the host as if it were reserved, with no new refusal code. Only waiters that are about to ask
  count, so that room doesn't stand empty for as long as the longest `Retry-After`. A waiter that doesn't
  fit the host changes nothing, so no host stands idle for a job it cannot take. The rule doesn't apply
  on a host that the job itself reserved or that has room kept for it, or to a job that
  [moves to another host](#post-v1leasesjob_idreplace), which already had its turn. No room is left under
  it to a waiter with kept room, to a waiter whose project has another first job, or to this job's own
  project's first job, for which "Its room" below applies.
- *Refused for good.* A waiter whose lease is refused 402 or 422 loses its waiter record at once, and its
  age with it. A newer job that has taken over its `queue_key` keeps the record.
- *Release.* A reservation ends when its waiter is placed or its waiter record is removed, or
  15 minutes after it began, whichever comes first. A waiter whose reservation timed out may
  reserve again at once, but on another eligible host when one exists, so no single host stays
  reserved for one waiter more than 15 minutes in a row while another could take its turn.
- *Retry wait.* A lease refused 503 `no_capacity` that is a waiter gets a `Retry-After` that
  grows with its platform's queue: the number of waiters not yet placed divided by 4, rounded up,
  at least 5 and at most 30 seconds. So a long queue asks about four times a second altogether,
  and freed room is still found at once. The waiter holding the platform's reservation and the
  five oldest waiters keep 5, because the next reservation usually goes to one of them. So do the
  five waiters that are next for a Boat sandbox (see below). A waiter that was also offered to Boat and
  refused there gets the same wait, however long Boat, a start limit or the account's limit would ask
  for: "Older waiters first" leaves freed room to it around the time it was told. A client that waits the
  full time keeps its place, because a waiter lasts 100 seconds. A lease that is no waiter, such as a
  Boat-only one or one for a platform without hosts, is told Boat's whole wait.
- *Boat order.* Boat sandboxes also go to the oldest waiters first. The order counts only waiters of
  the same account and platform that may use one (`allow_spill`, and nothing in `overflow.blocked_by`
  applies) and that asked within the last 35 seconds. A lease gets a ready sandbox only if more
  sandboxes are ready than waiters are before it. Otherwise it gets 202 `provisioning` only if a start is
  left for it: an account has at most twice as many starts under way as the broker runs at the same
  time. Every other lease gets 503 `no_capacity` and stays in the queue, where it can still get
  room on a host. A lease that is not a waiter (`placement: "boat"`, or refused `workspace_busy`) has
  nobody before it.
- *Binding hints.* A request with a binding `placement_hint` never becomes a waiter. It still
  binds to the hinted host, reserved or not.
- *Queue key.* A host can refuse a placed job at admission (for example `host_full` when a
  running job's memory grew after the last heartbeat). The client then books again under a
  new `job_id`, which on its own would restart the wait at zero and give the reservation away.
  The optional `queue_key` lets the waiter survive that. It is a string of 1–64 characters from
  `[A-Za-z0-9._-]`; any other type or value is 400 `bad_request` with `field: "queue_key"`.
  It is chosen by the client (ck-motor sends its own job id), scoped to the tenant, and has no
  meaning to the broker beyond this section. With a key:
  - A release takes the job out of the queue at once: it ends its reservation and its kept room, and the job
    counts as before nobody any more. But the record stays for 30 minutes, with the age, for a request under the
    same key. So a client can release a job before it asks under a new `job_id`: after a host refused it, after
    a restart when it doesn't know whether something was booked, or to use another checkout of the project.
  - The waiter is identified by `(tenant, queue_key)`, not `job_id`. Requests under any
    `job_id` with the same key refresh the same waiter and keep its `first_refused_ms`. The
    latest request's `job_id`, `vcpus`, `mem_mib` and constraints replace the stored ones:
    the age carries over and the new size is used.
  - When the waiter is placed, its record is kept, marked placed, for 30 minutes from that
    placement. A later request with the same key within those 30 minutes becomes the waiter
    again with the original `first_refused_ms`. After 30 minutes, or once the record is
    dropped from a full table, the key starts a new waiter.
  - The same holds when the job gets a Boat sandbox, ready or still starting (202
    `provisioning`), except that a reservation it holds ends at once. If that sandbox never
    starts, the job's next request that reaches the queue finds its old place.
  - If the waiter held the platform's reservation when it was placed, the reservation is not
    released at placement. It ends when a heartbeat from the reserved host lists the placed
    job (any state), when 120 seconds pass after the placement with neither such a heartbeat
    nor a new request under the key, or at the usual 15-minute limit counted from when the
    reservation began, whichever comes first. A new request under the key while it lasts is
    placed by the normal rules: on the reserved host once its effective free figures cover
    the request, or on any other host that fits it first.
  - If the reservation had already ended, a waiter returning with its original age competes
    as the oldest waiter as usual. When it next reserves, the host it was last placed on comes
    first among eligible hosts, then the usual shortfall order.
  - The key never binds a placement to a host and never overrides `placement_hint`,
    `avoid_host` or exclusions. A request with a binding hint still never becomes a waiter.
    On Boat-only leases (`placement: "boat"`) the key is accepted and hashed and has no effect.
  - Without a key, nothing in this section changes.
- *First of its project.* [`POST /v1/leases/first`](#post-v1leasesfirst) marks one waiter of a project,
  which must have a `queue_key`. A waiter stores the `repo_hash` and `workspace_key_hash` of its latest
  request for this. The mark changes only the order inside the project:
  - *Its room.* When another job of the project is about to be placed on a host by the normal rules, and
    the first job could be placed on that same host at that moment but no longer afterwards, the host's
    room is kept for the first job instead. The other job is refused 503 `no_capacity` with
    `reason: "project_first"` and is a waiter like any other. "Could be placed" means the host passes all
    checks for the first job, its workspace is not in use there, and its size fits the effective free
    figures. The first job must also have asked in the last 35 seconds. If the first job does not fit
    there, or there is room for both and they don't share a workspace, the other job is placed as usual,
    so no host stands idle for a job it cannot take.
  - *How long.* The room is kept for 35 seconds, longer than the longest `Retry-After` a waiter gets from
    the queue. During that time the first job's size counts as used on that host for every other request.
    A first job has at most one kept room. The room is freed when the job is placed anywhere, when it
    asks and still cannot be placed, or when the time ends.
  - *Its reservation.* When another waiter of the project is due to reserve a host, the first job reserves
    in its place if it has an eligible host, and the two exchange their `first_refused_ms`. The project
    therefore gets no more turns than before. Marking a job ends a reservation that another waiter of its
    project holds and has not been placed on; the next placement request elects again.
  - *Retry wait.* While it is a waiter, the first job keeps a `Retry-After` of 5 seconds wherever it stands
    in the queue, also when Boat refused it too.
  - *End.* The mark ends when another job of the project is marked, when the waiter record is removed, when
    the job comes back with another platform or `repo_hash`, or when a kept room passes without the job
    asking even once. A placement does not end it: a job that a host refused at admission returns
    under the same key and is still first. Nor does a refusal with `workspace_busy`: the job is still first
    when its workspace is free again. Until then, no room is kept for it.
  - *Boat.* A job refused `project_first` is offered to Boat exactly like a job refused for capacity. In
    the Boat order the first job and the oldest waiter of its project change places, so the project
    gets no more sandboxes than its waiters' ages give it.
- *Counting.* Each request that skips a host because it is reserved, or because its room is left to a
  first job or to older waiters, counts once in `host_placement_refusals_by_size` under reason
  `reserved` for that host.

The host's advertised `free_mem_mib` is already net of its own memory holds, so a reserved host
whose effective figures cover the waiter will admit it. A reservation changes neither host
admission nor any wire shape.

Every issued registered-host run token, including a lease re-request or replacement, keeps the
host-lost deadline at least `token_expires_at_ms + max_s × 1000 + 600000`. The deadline is stored
with the token's expiry before the reply is returned, and the alarm is re-armed: a host can admit
until token expiry, run for the full limit, then report within the ten-minute grace.

A host can take a job long before its command starts, because the upload, a wait for its checkout or for a
machine come in between. So while the job's host lists it in its heartbeats, the deadline is kept at least at:

- `started`: `start + max_s × 1000 + 600000`, where `start` is the broker's receive time of the first heartbeat
  that says `started`, less its `elapsed_ms`. That heartbeat fixes the deadline. No later one moves it, however long
  the host goes on listing the job: `elapsed_ms` stops at the job's limit, so a start computed anew would
  move along with the clock.
- `admitted`, before any `started`: `received + max_s × 1000 + 600000`, with the receive time of the first heartbeat
  that finds the deadline no more than `max_s × 1000 + 300000` ahead. So the deadline moves in steps of 300000 ms or
  a little more, and between two heartbeats it always leaves room for a whole run and nearly five minutes more.

Neither moves it past `token_expires_at_ms + max_s × 1000 + 7200000`, with the job's last run token, and the last
step up to there can be a shorter one: an
upload can take about two hours before it costs the build a part of its time. `elapsed_ms` counts as at most
`max_s × 1000` here. `reserved` moves nothing. A job that its host no longer lists keeps the deadline it has.

The deadline never moves backward, and the alarm follows it. Reattach issues only an attach token and does not move it. Neither the run
limit nor the reservation increases, and both stay reserved until the job is settled. When due, the alarm settles
`min(vcpus × last_elapsed_ms, reserved_vcpu_ms)`, zero without
proved elapsed time, and releases the rest. Usage and alarm settlement serialize; the first
transition wins. Usage after host-lost settlement is 409 `job_settled` and changes no totals.
While the broker itself is out of reach, and for two minutes after it is heard again, no job is settled as
host-lost, so a host that could not reach the broker can still report its usage as normal
(see [After an outage of the broker](runners.md#after-an-outage-of-the-broker)).
An unadmitted release can instead settle for zero at its release deadline, as described above.

Each nonzero settlement adds its settled vCPU-ms exactly once to the UTC-hour `runners` /
`vcpu_ms` aggregate. Zero settlements add nothing. Audit retries and repeated reports do not
count again. These hourly facts go to account's `RunnersUsageIngest`; the account ledger is not
the broker's reservation authority. Allowances are lifetime vCPU-ms; a missing row means 0, and
`unlimited` removes the budget gate. Prices and invoices are outside this contract; for some accounts the
broker does ask the account service whether there is credit left (see [Paid from credit](#paid-from-credit)).

### Limit per account

All accounts share the same servers and wait in one queue for them, oldest job first. A budget doesn't
protect that queue, because it only counts the CPU time an account uses in total: an account could send
100 builds at once, fill every server, and make everybody else wait behind it. So an account can have a
limit on how many vCPUs and how much memory its builds take up at the same time, on registered hosts and
on Boat together. Builds beyond the limit wait within the account and never enter the shared queue.

**Which limit.** The operator can give an account two numbers. An account without numbers of its own may
use 16 vCPUs and 49152 MiB (48 GiB), or has no limit when its allowance is `"unlimited"`.
[`GET /v1/tenant`](#get-v1tenant) returns the two numbers. For an account without a limit nothing in this
section applies.

**What counts.**

- A reserved job, until it ends, with its `vcpus` and with the memory reserved for it.
- A build whose Boat sandbox is starting, with its `vcpus` and with the whole memory of the sandbox. The
  build has the sandbox to itself, and its reservation has the same size once the sandbox is ready.
- A build that looks for a place, with its `vcpus` and with its stated `mem_mib` or the default, whichever
  is larger. It counts although nothing runs yet. Otherwise all builds of an account could enter the queue
  whenever the servers are full. A [Boat-only](#boat-only-leases) build can only go to a sandbox, so it
  counts with the whole memory of the sandbox from the start.

Two kinds of reserved jobs don't count, because they can no longer start: a job
[released](#post-v1leasesjob_idrelease) before a host admitted it, and a job no host has admitted
60 seconds after its newest run token expired. Ten minutes after its booking a job of the second kind that its host has never listed is
[released as well](#unused-place). If a host reports such a job as admitted after all, it
counts again.

A job that already has its reservation or its Boat provisioning record is not checked again when its
lease is repeated or [moved](#post-v1leasesjob_idreplace). There are two exceptions. A host with a higher
ceiling can give a moved job more memory. What is added must then fit beside everything that counts, or
the job stays where it is and the answer is 503 `no_capacity` without a `reason`. The other is a job that
no longer counts because its run token expired unused: its room may be taken by now. A repeated lease is
checked like a new one, and can be refused `account_limit` until there is room; the reservation stays as
it was. Moving it is checked in the same way, but answers 503 `no_capacity` without a `reason` while there
is no room.

**Before a Boat sandbox.** A build that no server can take now needs room for the whole sandbox before it
gets one. It gets it when the sandbox fits beside everything that has a place and beside the account's
older builds. Otherwise it is refused `account_limit` as below, but keeps the room it has and its place in
the shared queue, so that a server can still take it. The account's younger builds that only look for a
place don't count here. If they no longer fit once the sandbox is taken, the youngest lose their room. At
their next request they are refused `account_limit` like any build without room, and keep their age.

**Order.** An account's builds get its room by age, counted from a build's first request. A build may look
for a place when it fits what is left after everything that counts and after all older builds of the
account that are waiting for room and asked in the last 35 seconds. So a large build isn't passed again
and again by small ones. In return, part of the account's own limit can stay unused until the large build
fits.

A build that may look for a place keeps its room as long as it asks again within 120 seconds, not counting
an outage of the broker, unless an
older build takes the room for a Boat sandbox. It also loses the
room when it is refused `workspace_busy`, because it then waits for its own earlier job, when it is
refused for good, and when it is [released](#post-v1leasesjob_idrelease). If it comes back asking for more vCPUs or memory, it is checked again with its old age.

A build is recognised by its `queue_key`, or by its `job_id` without one. With a `queue_key` it also keeps
its age under a new `job_id` for 30 minutes after it was placed or released, for example when a host refused it at
admission or its Boat sandbox never started. The broker remembers at most 256 builds of an account. When
that many are known, a new one replaces the build that was placed longest ago. If all of them are
waiting or looking for a place, a further build is refused without being remembered, so its age isn't
counted yet.

**Waiting for reserved time.** A build that is refused `budget_reserved` (see [Reserved time](#reserved-time))
stands in the same line as the builds that wait for room. It loses the room it had, keeps its age, and
younger builds leave room for it by the rule above. It then needs both, enough time and room.

**Refused for now.** While the account has no room, `POST /v1/leases` answers 503:

```text
{"error":"no_capacity","reason":"account_limit",
 "account_limit":{"max_vcpus":16,"max_mem_mib":49152,"used_vcpus":12,"used_mem_mib":24576}}
```

All four members of `account_limit` are integers and always present; memory is in MiB. `used_vcpus` and
`used_mem_mib` are everything that counts now, without this build and without the account's other builds
that wait for room. They can be small enough for this build to fit: then an older build waits before it.
`Retry-After` grows with the number of the account's builds that wait for room: that number divided by 4,
rounded up, at least 10 and at most 30 seconds. Room comes back as soon as a build ends or is released, so
keep asking with the same body. The build isn't offered to Boat and isn't a waiter in the shared queue,
unless only the Boat sandbox was too large for the room that is left. Then it is still a waiter and gets
the wait of the shared queue. In both cases it gets none of the members `overflow`, `queue`, `first_job_id` and `can_go_first`.

**Refused for good.** A build that alone is larger than the limit gets 422 without `Retry-After`. So does
a build whose Boat sandbox alone is larger, if nothing but Boat can ever take it: it is Boat-only, no host is
registered for its platform, or it fits none of them (step 4 of [`POST /v1/leases`](#post-v1leases)).

```text
{"error":"no_host_fits","max_vcpus":16,"max_mem_mib":49152,"reason":"account_limit"}
```

Here `max_vcpus` and `max_mem_mib` are the account's limit and say nothing about the servers, which may
take larger builds from other accounts. Without `reason`, they are the ceilings described in step 4 of
[`POST /v1/leases`](#post-v1leases). `reason` has no other value on this error. A client that doesn't know
the member still reads a correct refusal.

`test-vectors/runners/account-limit.json` records exact request and reply bytes.

### Paid from credit

Some accounts pay for their builds from their CortexKit credit. A lifetime allowance makes no sense for
them, because the credit already says how much they can use. So the operator marks such an account as paid
from credit. Its `allowance` is then `"unlimited"`, and a new build is refused while the credit is used up.
Accounts without the mark never see anything of this section. [`GET /v1/tenant`](#get-v1tenant) tells them
apart: `credit_state` is `null` without the mark.

A marked account always has a [limit](#limit-per-account) on what it runs at once. Without numbers of its
own that is 16 vCPUs and 49152 MiB, although its allowance is `"unlimited"`.

**Which builds are refused.** Without credit, `POST /v1/leases` answers 402 to a new build:

```text
{"error":"no_credit"}
```

There is no `Retry-After`, because waiting doesn't help; only new credit does. The build isn't reserved and
waits in no line, neither the account's own nor the shared one. A build that was waiting when the credit
ended gets this reply at its next request, and a host that was reserved for it is free at once. If it is
asked for again later, its age starts anew. The same holds for `budget_exhausted`.

`budget_exhausted` is also a 402 but means something else: the operator gave the account a fixed amount of
CPU time, and that is used up. The person can't change that, but can add credit. While part of that time is
only reserved by other builds, the answer is 503 `no_capacity` with `reason: "budget_reserved"` instead.

**What goes on.** The broker never stops a build because the credit has ended. A build that runs finishes.
A build whose Boat sandbox is starting or booked goes on as well, and repeating its lease works as before. A
build whose Boat sandbox failed to start is a new build and is checked like one.

A build that is reserved on a host can still start with the run token it has. But until a host has admitted
it, every new run token needs credit, even while the last token is still valid. Otherwise an account could
reserve many builds while it has credit, keep renewing them, and run them after it has ended. Without credit,
repeating the lease is refused like a new build. The reservation stays as it was, and repeating the lease
works once there is credit again, unless the build has been [released](#unused-place) by then. [Moving](#post-v1leasesjob_idreplace) such a build needs credit too, and
answers 503 `no_capacity` without it. [Reattach](#post-v1leasesjob_idreattach) needs none, because its token
can't start a build.

So the credit can go below zero by what the account's last builds cost. New credit pays for that first.

**How soon a change shows.** The broker doesn't ask the account service for every build, but remembers the
last state. A used-up credit is remembered for 60 seconds, so new credit works within a minute. That there is
credit is remembered for two hours, and the hourly reports about the account's usage bring newer news.
So builds can still start for a while after the credit has ended.

**When the credit can't be read.** The account service doesn't answer in time, fails, or sends an answer
that makes no sense. The last known state then still counts for up to 24 hours if there was
credit. In every other case the reply is 503 `unavailable` with `Retry-After: 5`. Here this means that
the broker doesn't know whether there is credit. Ask again, and don't tell the person that the credit is
used up. An account that is being deleted gets 403 `account_closed`.

**An account that isn't billed.** The mark alone doesn't make an account pay: the account service must bill
it as well. As long as that service says that it doesn't, builds would be free, so a new build gets the same
503 `unavailable`, and no earlier state counts.

**An account that isn't active.** If the account service answers that the account isn't active, for example
because it is suspended, that is a clear answer and not a failed read. A new build gets 503 `unavailable` at
once, and no earlier state counts. The account can become active again, so the client may ask again.

`test-vectors/runners/no-credit.json` records exact request and reply bytes.

### Hosts that admit only listed accounts

An operator may register a placement host with an **account list**: one or more lease subjects
(`acct:<ULID>` or `org:<ULID>`). Hosts registered without a list admit every account, as before.
The list is set at registration, before the host's first heartbeat makes it placeable, and an
operator can only add to it: to stop a host admitting a subject, retire the host. The one removal
is erasure, below. So a host never holds data for a
subject that is not on its list.

For a lease whose subject is not on a host's list, every rule in this contract treats that host as
if it were not registered:

- It is never selectable, and the [never-fits](#post-v1leases) candidates leave it out.
- When step 4 of [POST /v1/leases](#post-v1leases) decides between `platform_unsupported` and
  `no_capacity`, it counts only hosts that admit the subject. So a platform that only listed hosts
  serve is 400 `platform_unsupported` for any other subject, and no reply names or hints at those
  hosts.
- A `placement_hint` or `avoid_host` that names it is a value naming no registered host.
- `/replace` never picks it, and a waiter's reservation never names it.

For a subject on the list, the host is an ordinary placement host. Its per-job ceilings
(`max_job_vcpus`, `max_job_mem_mib`) bound each job as on any host, so a host whose free capacity
is the sum of several fixed-size job slots never receives one job larger than a slot.

Account closure and erasure: the broker lists in a listed host's `closed_subjects` only subjects
on its list, and it never waits for that host's [erasure answer](#account-erasure-in-heartbeats)
for any other subject. When a subject's erasure is complete (every answer recorded), the broker
removes the subject from every list: no host holds data for it any more. A listed host whose list
becomes empty admits no account; it never falls back to admitting every account.

The host keeps its own copy of the list and refuses at admission any run token whose `sub` is not
on it. That second check stops a wrong broker setting from reaching the host. The broker's list
decides placement; the host's copy is only a guard.

## Boat placements

When no registered host fits a lease, or every host that fits is busy with its workspace, the
broker can spill it to a Boat (boat.dev) sandbox that it
drives through Boat's API. Boat is off unless `BOAT_ENABLED` is `"true"` and every Boat setting
is configured; with it off no lease goes to Boat, while sandboxes that already exist are still
stopped and cleaned up. A lease whose platform differs from `BOAT_PLATFORM` never goes to Boat
either.

**Accounts that may use Boat.** Boat is only for accounts for which the operator has set
`allowances.boat_only_allowed` to 1; the default is 0. The name is narrower than the meaning, because the
setting was made for [Boat-only leases](#boat-only-leases) alone and older broker versions read it under this
name. For any other account a lease with `allow_spill: true` is not refused, but is treated in everything as
if it had said `false`: placement, the queue, the replies and their `no_host_fits` ceilings, and our counters.
Only the lease hash keeps the value that was sent, so a re-request must still repeat it. If an account loses
the right, a job whose sandbox is starting or booked keeps it and runs to its end; re-request, reattach,
finish and release work as before.

`BOAT_SPILL_ENABLED` (`"true"` or `"false"`) governs only spill of ordinary leases; with
it `"false"`, ordinary leases never spill but [Boat-only leases](#boat-only-leases) still run.
Turning it off affects only new admissions; an already admitted provisioning claim or booked job continues.
Each tenant may have at most `BOAT_MAX_SANDBOXES` sandboxes whose machines may be running
(confirmed stopped sandboxes do not count), and **a sandbox serves at most one live lease**. Placement hints never select a sandbox.

**Cleanup and provider debugging.** Idle ready sandboxes with no claim or live lease are
**deleted directly** after `BOAT_IDLE_MS`, without stopping or taking a stop snapshot. The broker
never resumes, restarts or recovers a stopped sandbox; stopped entries left by an older broker
are deleted by cleanup or reconciliation. Delete intents are persisted in D1 before Boat DELETE.
A direct deletion of a running sandbox holds capacity until deletion completes.
A `lost` finish retires the sandbox: the client cannot prove its job stopped, so the sandbox is
deleted rather than booked again. A `cancelled` or `timeout` finish with `run_ms` 0 retires it too when
it comes 2 minutes or more after the booking, because a job that never started in that time was stuck
in the runner's preparation. Other finish outcomes retain ordinary ready reuse.

A start still unready after `START_TIMEOUT_MS` (5 minutes) gets the bounded timeout diagnostic,
then is stopped and deleted normally. Only while `BOAT_KEEP_TIMED_OUT` is on (off by default) is it
marked `kept_for_provider` instead, when fewer than two boxes are already kept across
all tenants. D1 `provider_sandboxes.kept_at_ms`
persists the reservation. A kept sandbox never takes a job and frees running capacity only once
its stop is confirmed. The broker logs `boat_sandbox_kept` with `{sandbox_id, incarnation,
started_at_ms, timed_out_at_ms}` and no tenant or workspace. Cron deletes it 24 hours after it
was kept, or earlier after `node scripts/operators.mjs release-kept-sandbox <sandbox_id> --execute`
queues a deletion request. The public alert `boat_sandbox_kept` remains active until deletion
completes, so the operator can send its id to Boat before its logs are deleted.

**Stuck stops.** A delete-bound stop still unconfirmed after 15 minutes is checked against Boat
again. With neither a claim nor a live lease, any fresh state other than `running` or `starting`
allows direct deletion; running or starting resends the stop. A claim or lease appearing during
the read blocks deletion. The switch logs `boat_stop_stuck_deleted` alongside `boat_stop_stuck`.
A kept box never uses this deletion fallback. A stopping delete-bound sandbox only frees its cap
slot after a stuck report and a post-deadline read of `archiving` or an ended state. A kept box
requires stop confirmation. Ordinary confirmed-stopped deletions do not count toward the cap.

**Per-lease spill policy.** The required `allow_spill` member is strictly a JSON boolean; a body
without it, or with any other value, is 400 `bad_request` before any job claim or Boat call.
`false` requires a registered host: when placement refuses,
the broker returns that refusal unchanged (including its status, body and Retry-After; a
`no_capacity` body may name Boat's limits in [`overflow`](#error-catalog)), never
claims or creates a Boat sandbox, makes no Boat calls and leaves no spill record for that lease.
For example, a full registered fleet returns 503 `no_capacity` with Retry-After `5` or more, and a job
larger than every registered host's per-job ceiling returns 422 `no_host_fits` whose
`max_vcpus` and `max_mem_mib` count registered hosts only.
`true` allows ordinary spill behavior, if the account [may use Boat](#boat-placements); otherwise it means
the same as `false`. The member itself is per lease, so callers sharing a fleet account can choose
independently.
It does not override the Boat enablement, platform, size or budget gates.

### Boat-only leases

A lease with `placement: "boat"` asks for Boat directly, even when a registered host has room. It
exists so an operator can run the same job on Boat and on a registered host and compare them
before real spill is turned on.

- **Account gate.** The account must be one that [may use Boat](#boat-placements)
  (`allowances.boat_only_allowed` is 1). Otherwise the reply is **403**
  `{"error":"boat_only_not_allowed"}`, decided before any job claim, reservation or Boat call.
- **Spill flag.** It requires `allow_spill: true`. With `allow_spill: false` the body is 400
  `bad_request` with `field: "placement"`, before any job claim.
- **No registered host.** Step 4 of the lease order is skipped: no registered host is considered,
  `placement_hint` and `avoid_host` choose nothing (they still count in the lease hash), and no
  explicit-only binding applies.
- **Boat gates.** `BOAT_ENABLED` and `BOAT_PLATFORM` apply as for spill. `BOAT_SPILL_ENABLED` does
  not. With Boat off, or a platform other than `BOAT_PLATFORM`, the reply is 503 `no_capacity`
  with Retry-After `5`. A lease whose `timeout_s` exceeds `BOAT_MAX_TIMEOUT_S`, or that no Boat
  size fits under the eligibility rule below, is **422** `no_host_fits` whose `max_vcpus` and
  `max_mem_mib` count Boat sizes only, computed as in step 4, and is 0 for both when the timeout
  is what fails. Like any `no_host_fits`, it leaves no Boat claim or spill record.
- **Everything else is a Boat spill.** Budget, [credit](#paid-from-credit), the [limit per account](#limit-per-account), the shared Boat breaker, start limits, the sandbox cap, warm reuse,
  workspace affinity, provisioning hold, booking, billing on the broker's clock with the
  60-second minimum, finish, release and reattach refusals, and replace refusal are exactly as
  for a spilled lease. Its usage is charged to the tenant like any Boat job. The start-health pause
  described below does not apply to it.
- **Record.** `boat_only` in D1 `provider_jobs`, or in the view `builds`, is 1 for such a job and 0 otherwise, so parity runs
  can be separated from real spill. `test-vectors/runners/boat-only-lease.json` pins a granted
  request and its canonical bytes, the 403 for an account without the gate, and the 400 for
  `allow_spill: false`.

**Eligibility.** The lease's platform equals `BOAT_PLATFORM` (`linux-x64`), its `timeout_s` is at
most `BOAT_MAX_TIMEOUT_S` (default 7200; the deploy preflight requires 10 to 7200, because the
sandbox stops itself six hours after its create and must outlast the run and its deadline grace), and
`BOAT_SIZES`
(the usable `{type, vcpus, mem_mib}` measured inside each Boat size) has a size with
`vcpus ≥ job.vcpus` and usable `mem_mib ≥ max(stated, B(job.vcpus))`, where `stated` is 0
when the lease states no memory. `B(v)` is the Boat default: `2048 × v`, or
`min(max(4096, ceil(1536 × v / 1024) × 1024), 2048 × v)` when `JOB_DEFAULT_MEM_REDUCED` is `"true"` (the registered-host
default `D1` without a ceiling). So a lease without stated memory fits a size only when `B(v)` fits
its usable memory: with a `large` size of 8 vCPUs and 12800 MiB usable, up to 6 vCPUs with the
switch off and up to 8 with it on. The smallest qualifying size is used. The Boat token
keeps that size's configured usable memory, not the registered-host allocation, because the
job owns the sandbox. No
fitting size is 503 `no_capacity`, or 422 `no_host_fits` when no registered host has the platform or
none could ever fit the lease either (see step 4 of the lease order). A lease above `BOAT_MAX_TIMEOUT_S` never goes to
Boat: it gets the registered-host answer, 503 `no_capacity` when no host
has room now, or 422 `no_host_fits` with both ceilings counting registered hosts only when no host's
ceiling could ever fit it. Either 503 names the limit in [`overflow`](#error-catalog).

**Order.** The budget candidate is computed first, exactly as for hosts; if the lease is refused 402
`budget_exhausted` or 503 with `budget_reserved`, no Boat call is made. After Boat refuses a create with 402
or returns 429 or 503, the shared gate refuses new Boat placements with 503 `no_capacity` and
the remaining wait as Retry-After, or a waiter's own wait (see "Waiter reservation"). A billing or start-limit refusal on create does not pause
setup or status checks on machines already started.
Then, in one transaction that computes the budget candidate again, with the same two refusals, a provisioning record keyed by `job_id` claims a pool slot. A sandbox records the
`workspace_key_hash` and `repo_hash` of the lease last booked on it; an entry with no recorded
hash matches nothing, and the hashes are compared for equality only. Placement takes (a) a running,
ready, free sandbox that last served the same workspace, oldest first; (b) one that last served the
same repository, oldest first; (c) any running, ready, free
sandbox of the right size, oldest first; or (d) a fresh sandbox under the cap. A lease never waits
on a resume. A ready sandbox whose remaining Boat TTL is insufficient is retired and the lease
is placed afresh; it is never stopped and restarted. Placement hints never select a sandbox.

**Start-health pause.** The broker records how each Boat machine start ended: it came up, or it was
not ready within the 5-minute start limit. When at least 4 starts ended in the last 60 minutes and
more than half of them were not ready in time, the broker starts no new Boat machine for spilled
leases for 30 minutes. It then admits one such start as a try: if it comes up, spills are normal
again; if it does not, the pause repeats, for 60 and then 120 minutes. A spilled lease that would
need a new machine start while this pause holds gets the registered-host answer, 503 `no_capacity`
with its Retry-After, and leaves no Boat claim or spill record. A lease that is booked on a sandbox
that is already up is not affected. A lease with `placement: "boat"` is never refused by this pause.
No reply shape changes.

Creates count against the tenant's hourly start limit: its operator-set account limit (1 to 1000),
otherwise `BOAT_MAX_STARTS_PER_HOUR` (6). A claim whose create is not sent yet counts as a reserved start;
admission includes these plus the starts sent in the last hour. When the create goes out, the
claim's start counts as sent instead. A claim that ends before that frees its start. A sent create
is never refunded on failure or a lost reply, but exact-key replays count only once. D1 records
sent creates by UTC calendar day for spend reporting, not admission.

`BOAT_MAX_STARTS_PER_DAY` is an optional admission cap for the whole Boat account: sent starts
in the last 24 hours plus live start reservations across all tenants may not exceed it. A
reservation not sent within 10 minutes stops counting. Since 7 December 2026, production runs
without the broker's daily cap: Boat's plan limits apply and the per-account hourly limit remains
in force. The daily warning counts only sent starts in the rolling 24-hour window and warns at
80% of the valid configured cap, or, if unset, the latest daily limit reported by Boat when it is
a positive safe integer. Without a valid warning limit there is no warning; a set but invalid cap
does not fall back to the Boat limit.

While Boat's `/limits` says that the plan has hours left and the wallet holds $5 or less, the broker also
sends no start above those the plan includes in a rolling minute, hour or day, because the wallet would
pay for it. This counts starts and reservations like the daily cap.

A ready sandbox may be reused at any limit. Past the hourly limit, a configured daily cap or the plan's
included starts, with no ready sandbox, the lease gets 503 `no_capacity`. `Retry-After` runs until a start leaves that window.
It is 5 seconds instead if the hourly limit, or Boat's own start limit, is reached while the tenant has a
sandbox of the right size that runs or starts, because that one may come free. A waiter is told the wait
of its queue in every case (see "Waiter reservation"). Lack of a cap slot is also 503 `no_capacity`.

**Provisioning hold.** The claiming transaction reserves a provisioning hold of
`min(vcpus × 60000, vcpus × max_s × 1000)` vCPU-ms, the minimum a booked Boat job is charged; it
appears in the tenant's `reserved_vcpu_ms`. Booking turns the hold into the job's reservation. A
record that ends without a booking (it expired, the job was released, Boat refused the start, or the budget was gone)
**charges the hold** if a Boat create was sent for it: it moves to `settled_vcpu_ms`,
reason `lost`, on the broker clock, and like every Boat settlement is never counted in the usage
aggregate. This includes a create whose reply was lost: Boat may have started the machine. A record that started nothing releases its hold.

**Provisioning reply.** While the claimed sandbox starts (until Boat reports it `ready` and
`hydrated`, then through setup), the answer is **202** with exactly
`{"status":"provisioning","retry_after_ms":5000}`. A re-request with the same `job_id` and lease
hash joins the record and answers from broker state; a different body is 409 `job_conflict`. A
record has a 360-second deadline from the claim, and a new one from the moment its create is sent
to Boat: the sandbox's 300-second start window plus
60 seconds for the create request and timeout handling. A create can queue behind other starts
before it is sent, so the 202 answers can go on for up to 12 minutes. If the sandbox times out before the
record expires, the next request ends the record and answers once with 503 `no_capacity` and
`Retry-After: 60`. A start refused by Boat is likewise answered once with 503 `no_capacity` and
Boat's wait. After expiry or that refusal reply, the next request starts over: for a lease not
restricted to Boat, registered hosts are tried first, so the same `job_id` can get an ordinary
host reply (201, no `provider`).

If Boat stops or removes the claimed sandbox before the booking, the lease gets no refusal for it. Its
next request starts over in the same way.

A lease isn't tied to the sandbox that starts for it. When another ready sandbox of the right size
is free, the lease's next request takes it, in the order above, if its Boat TTL is long enough.
The hold moves along, the start that is left behind charges nothing, and its sandbox serves a later
lease. A start that wasn't sent to Boat yet is given up. The client only sees the 201 earlier.

**A free sandbox books at once.** When a ready sandbox of the right size is free, the broker checks that
its runner still takes jobs and books it in the same request, so the first answer is the 201. Only a lease
that has to wait leaves a provisioning record. If two leases ask for the same sandbox at the same time, one
gets it, and the other goes on as if it had not been free.

**Booking.** The reservation is booked in the request that returns the lease, in one transaction
that re-checks the budget (counting the record's own hold as available; if the lease is refused for it, 402 or
`budget_reserved`, the record ends too) and that the record is
the same one the request read (same generation and lease hash, before its deadline on the
broker's current clock, a sandbox of its size), and only if Boat's auto-stop for the sandbox falls
after the lease's deadline. Anything else answers 202, and the re-request decides afresh. A
booked Boat job is **admitted at booking**: release answers 409 `job_admitted`. The key file is
then written and read back; if that fails the job stays booked and re-requests answer 202 while
the broker retries, and after 3 failures the job settles as `lost`.

**Reply.** **201** with exactly these fields, in this order (reattach uses the same shape with
200 and an `attach` token):

```text
{provider:"boat", lease_id, job_id, placement:{host:"boat:<sandbox_id>", vm:"<sandbox_id>"},
 ssh:{endpoint, host_key, user}, runner_port, job_token, token_expires_at_ms, max_s, reserved_vcpu_ms}
```

Host replies are unchanged and carry no `provider`. The job token's `aud` and `placement.host`
are `boat:<sandbox_id>`, with Boat's sandbox id verbatim (grammar
`^bx_[23456789abcdefghjkmnpqrstuvwxyz]{8}$` from Boat's OpenAPI file); the colon can never
match a registered host id. The token's `mem_mib` is the chosen size's usable `mem_mib`, the
sandbox's whole usable memory, not the fleet formula. `runner_port` is 9443.

**SSH transport.** ck-motor connects to `ssh.endpoint` (`host:port`, an IPv4 or bracketed IPv6
host) as `ssh.user`, pins `ssh.host_key` (exactly `ssh-ed25519 <base64>`, no options or comment),
and opens one local forward to `127.0.0.1:<runner_port>` with `-N`, then runs the normal token and
admission challenge over it. The endpoint and host key come from Boat's `POST /sshkey` reply,
fetched once per created sandbox incarnation, and every re-request and
reattach returns the sandbox's current pair. The sandbox's `~/.ssh/authorized_keys` holds exactly
one line, for the lease's requester Ed25519 key (the one `cnf.jkt` names):

```text
restrict,port-forwarding,permitopen="127.0.0.1:9443",command="/bin/false" ssh-ed25519 <base64(string "ssh-ed25519" || string pk)>
```

SSH strings are a big-endian uint32 length followed by the bytes. A re-request or reattach with a
different requester key rewrites the line to that key before any token is returned. While Boat doesn't
take or return the file, a re-request gets 202 `provisioning` and a reattach 503 `unavailable`. The job
runs on meanwhile, and the client asks again. Finish,
settlement and a deadline rewrite the file empty. The file is hygiene, not revocation: the tenant
has root in its own sandbox, and established sessions survive a rewrite.

**Settlement (broker clock only).** A finished or lost Boat job settles
`min(max(vcpus × (settled_at_ms − booked_at_ms), vcpus × 60000), reserved_vcpu_ms)`, where
`settled_at_ms` is when the broker received the finish or observed the loss. At the host-lost
deadline an unfinished Boat job settles its full reservation with reason `deadline`. If its
sandbox stops or fails under the lease (Boat's auto-stop, a Boat fault, a guest crash) or the key
file reads back differently three times, the job settles with reason `lost`, and lease re-request, reattach and
finish answer 409 `sandbox_lost`. Boat settlements update the tenant's budget totals but are
**never counted** in the `runners` / `vcpu_ms` usage aggregate; their facts (and Boat's own
machine-time meter per run window) are recorded in D1 only, until a billing rule exists.

**Image obligations** (the tenant sandbox image):

- Tenant sandboxes are created confined (`noEnv`), so the snapshot must not depend on any account
  secret, and is built from a `noEnv` sandbox through the clean image pipeline.
- The broker writes `/etc/motor/tenant/id` after every create, once Boat reports the
  sandbox hydrated, root-owned `0444`, holding the sandbox id as ASCII with no newline: it stages
  the id with Boat's file API at `/tmp/ck-motor-tenant-id`, then runs `sudo install -D -m 0444 -o
  root -g root /tmp/ck-motor-tenant-id /etc/motor/tenant/id && rm -f /tmp/ck-motor-tenant-id &&
  cat /etc/motor/tenant/id` and requires the printed id back. The runner reads it, refuses all
  connections while it is missing, and checks the token's `aud` equals `boat:<id>`.
- **Compile-cache provisioning.** The broker installs the sandbox's compile-cache provisioning
  after every create, once Boat reports the sandbox hydrated. Running ready sandboxes,
  including those serving a job, are brought up to the tenant's current key version without a
  restart: the alarm schedules a best-effort check every 60 seconds, and convergence may take
  longer, subject to the attempts below. For already-running sandboxes this refresh does not hold
  up booking, reserve a start, or count against an hourly or daily start limit. The runner re-checks
  the files on every admission. A stop, retirement or deletion supersedes an in-flight install;
  its completion cannot revive the sandbox.
  A guest reboot the broker does not see clears `/run`; an unchanged recorded version cannot
  detect that loss, so the cache is then unavailable until the next create.
  - **Paths and modes.** `/run/motor/cache/` is a root-owned (`root:root`) `0700` directory on
    tmpfs. It holds two root-owned files: `/run/motor/cache/read-key`, mode `0400`, and
    `/run/motor/cache/config.json`, mode `0444` (plus, only during a write, its temporary file).
    Neither file, nor any staging copy of one, is ever placed in `/etc` or anywhere Boat saves in
    a snapshot: Boat archives `/etc` in snapshots and swaps it late after a restore. The broker
    stages content through Boat's files API in a private `0700` directory with a random name
    under `/tmp`, which Boat never saves in snapshots, and removes the staging copy right after
    the install.
  - **`read-key`** is one UTF-8 JSON object with exactly the members `generation` (string),
    `access_key_id` (string) and `secret_access_key` (string): the read-only OVH credential of the
    sandbox tenant's cache tenant. The bucket policy confines that credential to exactly the
    tenant's store prefix and grants it no write. A read-write key is never written to a Boat
    sandbox. A raw key, or any other shape, is invalid and leaves the cache unavailable.
  - **`config.json`** is one UTF-8 JSON object with exactly the members `generation` (string),
    `tenant` (string, the cache tenant's subject, e.g. `acct:<ULID>`), `endpoint` (string),
    `region` (string), `bucket` (string), `prefix` (string), `storage_class` (string) and
    `enabled` (boolean). `prefix` equals `"tenant/" + tenant.replace(":", "-") + "/"`, e.g.
    `tenant/acct-01JTESTACCT00000000000000N/`. The broker installs a cache tenant's files only
    into that tenant's own sandboxes.
  - **Generations.** `read-key` and `config.json` carry the same `generation` value, an opaque
    string the runner only compares for equality and never orders. A generation is immutable
    except for `enabled`: a new key or any other changed config member is installed under a new
    `generation`, and `enabled` alone may be flipped in place. The runner activates a set only
    when both files parse and share one `generation`. A mixed set leaves the previous complete
    generation active, and a reused `generation` with changed contents makes the cache
    unavailable.
    The broker records the attempted and verified installed version per sandbox incarnation,
    comparing the pair (`generation`, `enabled`). The same version is not rewritten on later
    passes, including after its install attempts fail; a changed version gets its own attempts.
    A failed read of the tenant's desired cache state logs `boat_cache_key_install_failed` but
    changes neither installed files nor the recorded version. The broker claims no version for
    a failed read, so the next cleanup pass retries the read.
  - **Disable and removal.** A disabled tenant key is delivered with `enabled: false` under the
    same generation, disabling cache use without removing the credential. A deleted or missing key,
    or a closed account, removes both files and their temporary files, including on a running
    sandbox; the broker records the no-key state so later passes do not repeat the removal.
    `CACHE_KEYS_ENABLED` other than `"true"` does neither installation nor removal and preserves
    existing files. Turning delivery back on compares the current tenant state again.
  - **Atomic writes, key first.** Each file is written to a temporary file in
    `/run/motor/cache/` with its final owner and mode, then renamed over its final name. The
    broker renames `read-key` before `config.json`.
  - **Read-back.** After both renames, the broker runs
    `sudo sha256sum /run/motor/cache/read-key /run/motor/cache/config.json` through Boat's exec
    API and requires each printed digest to equal the SHA-256 of the bytes it wrote. For a
    retryable failure it repeats the whole write, at most 3 attempts per version mismatch per
    incarnation; an unanswered Boat call or a 404 ends retries early. After that it logs `boat_cache_key_install_failed` and attempts to remove the files. Staging directories whose
    cleanup failed are retained for removal in a later pool step of the same incarnation. Neither
    installation nor cleanup failure blocks jobs.
  - **Cache tenant versus sandbox.** The runner takes the cache-tenant id only from `tenant` in
    `/run/motor/cache/config.json`, never from `/etc/motor/tenant/id`, which keeps holding the
    sandbox id for the admission audience `boat:<id>`. Two sandboxes with different ids can share
    one cache tenant and read the same prefix.
  - **Never gates readiness.** Missing, invalid or unverified cache files make the runner report
    `cache_unavailable` and build uncached. They don't delay `/run/motor/endpoint-ready`, don't
    hold back booking, and aren't a `sandbox_lost`.
- The runner listens only on `127.0.0.1:9443`.
- Once the runner listens with its signing keys loaded, the image writes `/run/motor/endpoint-ready`
  holding the sandbox id (the content of `/etc/motor/tenant/id`, a trailing newline allowed). The
  broker reads it with the fixed command `cat /run/motor/endpoint-ready` through Boat's exec API
  after every create, and books no lease onto the sandbox until it names this
  sandbox. `/run` is cleared at boot, so the marker always belongs to the current start. The
  endpoint removes the marker whenever it cannot admit jobs (its runner disk full, say) and writes
  it again once it can: before booking a sandbox that is already running from an earlier lease,
  the broker reads it once more and books only if it still names the sandbox; otherwise the
  sandbox is stopped and deleted.
- sshd sets `AllowTcpForwarding local`, `PermitTTY no`, `AllowAgentForwarding no`,
  `X11Forwarding no` and `PermitTunnel no`, and the boot unit empties `authorized_keys` on every
  boot.
- Nothing in the sandbox signs to the broker: no report key, heartbeat or usage report.

## Account closure

When a customer leaves, an operator closes the account (`close-account`, see
[runners.md](runners.md#close-an-account)); the broker records `closed_at_ms` on the account's D1
`allowances` row. Closure is permanent: there is no reopen.

- **New leases are refused.** A `POST /v1/leases` for a `job_id` the account's `TenantDO` holds
  neither a job nor a Boat provisioning record for is **403** `{"error":"account_closed"}`, with no
  `Retry-After`. It is final: the client must not retry it here. No placement, Boat call,
  provisioning record, reservation or D1 claim results.
- **Existing jobs run to their end.** A re-request of a job already placed or provisioning keeps
  its normal answer (201 with a fresh `run` token, or 202 while its sandbox starts, then 201), and
  reattach, release, finish, host heartbeats and host usage reports for existing jobs work as for
  an open account, so every job settles normally. Only a finished job can't be reattached any more.
  `GET /v1/tenant` keeps answering.
- **Boat sandboxes are retired.** The broker's Cron tells the account's `TenantDO` it is closed.
  From then on the tenant never claims or creates a sandbox again (even for a lease read as open
  just before the closure, which is refused 403 `account_closed`). Every sandbox no lease or
  provisioning record holds is stopped and then deleted at once; one under a live lease, or
  claimed by a provisioning record, is stopped and deleted as soon as that lease or record ends.
- **Hosts delete the tenant's data.** Heartbeat replies list the closed tenants a host reports in
  `closed_subjects`. Full [account deletion](account-deletion.md) also sends open erasure orders
  to every placement server. See [account erasure in heartbeats](#account-erasure-in-heartbeats)
  for how a server reports that it no longer holds anything.

## Pinned conformance evidence

Registered-host placements also increment the per-host D1 counter `host_grants_daily`
(`day` as UTC `YYYY-MM-DD`, `host_id`, `grants`) when TenantDO confirms the winning assignment,
at the same point as `host_placement_daily`. Selection alone, refused placement, dropped losers,
keep retries, lease replay and token re-signing do not increment it. Boat is not a registered host
and does not contribute. The counter contains no tenant, workspace or job data.

`test-vectors/runners/job-tokens.json` pins both token purposes and their header/claim bytes,
the fixed signing seed and its derived public key. `test-vectors/runners/job-tokens-workspace.json`
pins both purposes with `JOB_TOKEN_WORKSPACE_HASH="true"`, using the same deterministic signer
inputs and appending the lease's workspace hash after `purpose`. The existing vectors keep the
switch off. `test-vectors/runners/lease.json` pins the lease request and exact reply, including
the lease id and SPKI hash.
`test-vectors/runners/wait-s-lease.json` pins the immediate refusal with holding off, and the
validation replies for schema and strict JSON failures.
`test-vectors/runners/host-signature.json` pins the exact host signature input and signature.
`test-vectors/runners/usage-settlement.json` pins the report and settlement reply, plus accepted
reports with a working-set peak and with an explicit null working-set peak.
`test-vectors/runners/settled-reattach.json` pins a reattach for a job its host already settled by
usage report: the 200 `attach` reply with the lease's unchanged fields, and the identical tenant
read before and after it.
`test-vectors/runners/boat-lease.json` pins, with a recorded test size and the recorded test
requester key, the Boat 202 provisioning reply, the booked Boat lease reply, a finish call and
reply, `sandbox_lost` on reattach and finish, and the requester key's OpenSSH encoding and
authorized_keys line.

`test-vectors/runners/no-spill-lease.json` and `test-vectors/runners/no-host-fits-lease.json`
pin the registered-host-only refusals: a full host's 503 `no_capacity`, and the 422
`no_host_fits` for a job above the only host's per-job ceiling.

`test-vectors/runners/boat-only-lease.json` pins a granted Boat-only request and its canonical
lease bytes and hash, the account gate's 403, and the 400 for `allow_spill: false`.

`test-vectors/runners/stated-memory-lease.json` pins 4-vCPU leases stating 12288 MiB and 2048 MiB
(tokens carry 12288 and 8192 respectively), their lease hashes, a malformed `mem_mib` refusal and
a `no_host_fits` reply with `max_vcpus: 8` and `max_mem_mib: 16384` for a request above the memory
ceiling.

`test-vectors/runners/default-memory-lease.json` pins four registered-host lease replies with
`JOB_DEFAULT_MEM_REDUCED`, `JOB_TOKEN_MEM_BURST` and `JOB_TOKEN_WORKSPACE_HASH` on, as production
runs, so each token carries the `workspace_key_hash` a host requires: unstated 8-vCPU memory, two stated requests
above the smaller default, and an unstated 20-vCPU request on a 32768 MiB-ceiling host. It also
includes a hand-signed token, not broker output, for the host to refuse because its allocation
plus burst exceeds the accepted bound by one MiB.

`test-vectors/runners/account-closure.json` pins a closed account: its lease refused with the
final 403 `account_closed` (no `Retry-After`), and a signed heartbeat whose snapshot reports warm
entries for that closed account and for an open one, with the exact reply bytes
`{"ignored":[],"closed_subjects":["acct:<closed account>"]}`. A third, closed account the host
does not report stays out of the reply.

`test-vectors/runners/replace-lease.json` pins a replace of the lease vector's job onto a second
host (the 201 reply and its `run` token for that host), the old host's signed heartbeat that still
reports the job `started` with the reply `{"ignored":["<job_id>"],"closed_subjects":[]}`, the old
host's signed usage report refused with 409 `job_conflict`, and the tenant read showing the job on
the new host. `test-vectors/runners/long-lease.json` pins a 21600-second lease granted in full on
an unlimited allowance and the same body at 21601 refused with 400 `bad_request`, `field:
"timeout_s"`.

`workers/runners/test/vectors.test.ts` and `workers/runners/test/boat-vectors.test.ts` compare real
implementation output to those committed bytes. `workers/runners/test/job-token.test.ts`, `workers/runners/test/jwks.test.ts`,
`workers/runners/test/host-auth.test.ts`, `workers/runners/test/usage.test.ts`,
`workers/runners/test/rerequest.test.ts`, `workers/runners/test/replace.test.ts`,
`workers/runners/test/placement.test.ts` and `workers/runners/test/lease-concurrency.test.ts`
exercise the corresponding credentials, state transitions and accounting invariants. See
[runners.md](runners.md#tests-and-wire-vectors) for the full explicit test file list.
