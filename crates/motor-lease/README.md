# Hosted leases

`motor-lease` is an I/O-free library: it verifies compact job JWSs with a supplied
JWKS cache, binds requester keys, verifies one-use challenges and signs/verifies
host HTTP messages. Clocks are explicit. The caller owns tenant binding, durable
nonce/counter state, JWKS fetching, admission and all transport. Persist a counter
before signing and serialize host requests; retry bodies unchanged with a fresh
signature. `KeySet::refresh` filters unsupported, malformed and conflicting keys,
retaining usable Ed25519 keys; an error or empty usable result keeps the last good
set. This lets future key types coexist without blocking Ed25519 rotation.
`verify_token` requires the expected purpose and refuses lifetimes over 300 s.
`KeySet::should_refetch` records fetch attempts and requests a refresh every ten
minutes or for an unknown signing key at most once a minute. Call it before each
fetch attempt, then pass the fetched result to `refresh`.

`Nonces::verify` prunes timestamps older than twice the clock-skew window; an idle
host can also call `Nonces::prune` explicitly.

## Contract fixtures

The broker repository, `cortexkit-cloud`, owns `docs/runners-contract.md` and
`test-vectors/runners/`. `contracts/cloud/` mirrors the canonical files
verbatim, including optional workspace-hash job tokens
(carried only on registered-host placements, never on Boat placements),
the six-hour `long-lease.json` and
same-reservation `replace-lease.json` exchanges. `bad-request.json` now refuses
`timeout_s: 21601`; registered hosts accept up to 21600, while Boat's ceiling
is configurable up to 7200.
`contracts/digest-manifest.json` records source paths,
revision and SHA-256 values. The digest test checks every file and inventory
completeness. The conformance tests compare tokens, signing bytes, request bodies
and settlement replies directly to these external vectors; they never regenerate
or rewrite the canonical bytes.

`no-spill-lease.json` pins the ordinary lease-hash projection, excluding
`requester_jwk` and including an explicitly false `allow_spill` after `timeout_s`.
It also records the real broker's `503 no_capacity` and `Retry-After` when only a
full registered host is selectable, even with Boat enabled.

`explicit-only-leases.json` records two real lease-route exchanges with the
non-null hint `{"host":"explicit","vm":"warm"}`: a placed lease and a second
lease refused when that host is full. The hash tests use each request's pinned
`body_bytes` and `lease_hash`; the separate `staging-fra-1`/`t1` hash cross-check
is derived, not a route-generated vector.

Since `e483f20` the broker requires `allow_spill` on every lease body and
answers a body without it 400 `bad_request` before claiming the job; the fake
broker does the same. `lease.json`, `boat-lease.json` and
`settled-reattach.json` send `"allow_spill": true`. A re-request must
repeat the same `allow_spill` value.

`no-host-fits-lease.json` records the broker's final refusal for a no-spill
16-vCPU lease when the only registered host's per-job ceiling is 8 vCPUs: HTTP
422 with exactly `{"error":"no_host_fits","max_vcpus":8}` and no `Retry-After`.
The refusal is final for that request body; with spill allowed and Boat on, a
job that fits a Boat size still spills, and `max_vcpus` then counts Boat sizes
too. A host with no recorded per-job ceiling never produces it.

`bad-request.json` records exact request and reply bytes for 400 `bad_request`:
body-validation replies optionally name the failing member in `field`, using
`body` for unexpected members without echoing client input. Other 400 replies
can omit `field`. ck-motor carries only fields of at most 64 printable ASCII
characters into its lease warning and repository-routed refusal detail.

`account-closure.json` records a closed account. Its new lease is refused with
the final HTTP 403 `{"error":"account_closed"}` and no `Retry-After`; a
re-request of a job already placed or provisioning keeps its normal answer, and
reattach, release, finish and host reports still work. A signed heartbeat whose
snapshot has warm entries for the closed account and an open one gets exactly
`{"ignored":[],"closed_subjects":["acct:<closed account>"]}`. Since `e961a71`
`closed_subjects` is always present in a heartbeat reply: sorted `acct:<ULID>`
subjects, empty when none of the host's reported tenants is closed. Closure is
permanent.

`account-limit.json` records an account whose builds may use 16 vCPUs and 48 GiB
at once. A build beyond that waits: HTTP 503 `no_capacity` with
`"reason":"account_limit"` and an `account_limit` object. One larger than the
limit itself is refused for good, 422 `no_host_fits` with the same reason.
`no-credit.json` records an account that pays from its credit: without credit a
new lease is HTTP 402 `{"error":"no_credit"}` and no `Retry-After`. Both files
also record `GET /v1/tenant`.

`budget-reserved.json` distinguishes time that other jobs have reserved
(`503 no_capacity`, `reason: budget_reserved`) from time already used up
(`402 budget_exhausted`). Only the former is a reason to wait.

`client-member.json` records requests before and after a client upgrade. The
optional `client` member does not change the booking identity.
Its capability names must be distinct. A release request cannot carry it.

`wait-s-lease.json` records how the broker validates the optional `wait_s`
member of a lease request. It accepts whole seconds from 0 to 80. The wait
applies to a single request, not the booking or the build's queue budget.

`settled-reattach.json` records a reattach for a registered-host job that its
host already settled by usage report: HTTP 200 with a `purpose: "attach"` token
and the lease's unchanged id, placement, endpoint, SPKI hash, `max_s` and
`reserved_vcpu_ms`, and identical tenant totals before and after it. The broker
answers this way for 24 hours after such a settlement so a client that lost the
end of a job's output can reconnect and have the host replay it. Boat jobs and
jobs settled any other way still get 409 `job_finished`.

## Fake broker test executable

`motor-fake-broker` is a loopback HTTP test server, not a production broker. It is
refused for the `main` instance (also enforced by the pure `FakeBroker` model).
It serves the lease, reattach, release, heartbeat, usage and public JWKS routes. Reservations
and counters are in memory; restart is a test reset. It settles expired unreported
jobs as `host_lost`. A job settled by its host's usage report still gets an
attach token on reattach for 86400 s (`SETTLED_REATTACH_WINDOW_MS`) after the
report; `host_lost` and released jobs keep their 409. No job bytes are transported. Machine-worker authentication
is an exact configured test bearer mapped to a subject, not CK account acquisition.

```sh
cargo run -p motor-lease --bin motor-fake-broker -- \
  --runner-instance lease-test --config /path/to/test-config.json \
  --listen 127.0.0.1:0 --max-s 30
```

The config JSON contains `worker_bearer`, `subject` (`acct:<ULID>`),
`placement` (`host`, `vm`), `endpoint`, `endpoint_spki_sha256`, `kid`, a base64url
32-byte broker-only `signing_seed`, optional `announced_keys` (public JWKS keys),
and `registered_hosts` (`host`, `public_key` as a public requester-shaped JWK).
Never give the broker seed to `motor-host`, the job-executing host agent: possession
would let it mint its own leases. The endpoint is that separately run host's TLS
endpoint; this loopback control's HTTP listener does not terminate TLS.
The first stdout line gives its bound address; credentials are never printed.

`--refuse CODE` refuses leases with HTTP 403 before creating a reservation.
`--max-s SECONDS` simulates a budget-shortened runtime (including below 10 s).
`--max-vcpus N` simulates a fleet whose largest host holds N vCPUs: a new lease
asking for more is answered HTTP 422 `{"error":"no_host_fits","max_vcpus":N}`
before any reservation is made.
The reservation is `vcpus * granted max_s * 1000`. Model tests can set a finite
allowance to exercise budget shortening and the below-10 refusal; `--max-s` can
also deliberately issue a below-10 cap as a hostile-client test control.

Workspace and repository hashes are opaque caller-supplied values. The broker
checks exactly 43 base64url characters and compares equality; it cannot check the
HMAC without the caller's private per-machine salt. No path-hashing helper is
provided here. ck-motor owns HMAC-SHA256 derivation using the `ck-ws-v1\n` and
`ck-repo-v1\n` prefixes described in `contracts/cloud/runners-contract.md`.

## Delayed release

`POST /v1/leases/{job_id}/release`, authenticated by the same tenant's machine
bearer, takes exactly `{}` and returns 202 `{job_id, release_at_ms}`. The deadline
is the latest **run** token's expiry plus 60 s; attach tokens do not extend it.
While pending, both reattach and lease re-request return 409 `job_released`, so a
new token cannot outlive the scheduled zero settlement. A signed heartbeat from
the job's registered placement host, naming that job as `admitted` or `started`,
cancels release permanently: the job has reached admission and can bill normally.
Even a later `reserved` report cannot undo that admission. The original
still-valid token can connect after release is requested.
Releasing an admitted job gets 409 `job_admitted`.

At the deadline, an unadmitted job settles at 0 with reason `released`. That job id
is permanently closed to lease requests (409 `job_released`); a new run needs a new
job id. Repeat release returns the original 202 reply only before settlement.
After release settlement, release returns `job_finished` and reattach still
returns `job_released`; that marker takes precedence over other settled status.
A host admitting a released job must report an admitted/started heartbeat before
`release_at_ms`, or the broker settles zero and rejects later usage as `job_settled`.
The in-memory model's `FakeBroker::settle_due` and executable timer process release
and lost-host deadlines.

Run `cargo test -p motor-lease` for the digest, canonical conformance, authentication,
broker state-machine and real-loopback route tests.
