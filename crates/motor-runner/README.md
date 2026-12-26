# motor-runner

`motor-runner` is motor's build-server daemon. It receives workspace snapshots
from `ck-motor` over SSH, keeps Git mirrors, admits and schedules jobs, runs
them in the Linux sandbox or a per-job Windows VM, and retains their output for
replay. `Config::new` without job isolation uses an in-process backend for
tests; it is not an isolation boundary.

- [ARCHITECTURE.md](../../ARCHITECTURE.md): how the runner fits in.
- [docs/job-isolation.md](../../docs/job-isolation.md): what a Linux job sees.
- [docs/windows-jobs.md](../../docs/windows-jobs.md): the Windows VM backend.
- [docs/scheduling.md](../../docs/scheduling.md): capacity, queueing, disk
  admission and retention.
- [docs/compile-cache.md](../../docs/compile-cache.md): the shared compile cache.
- [docs/runner-install.md](../../docs/runner-install.md) and
  [docs/drain-and-rollback.md](../../docs/drain-and-rollback.md): installing,
  deploying and draining.
- [docs/server-gate.md](../../docs/server-gate.md): the operator-only
   `isolated_` tests.

## Tenant VM mode

For an in-sandbox admission endpoint instead of a VM host, add
`--tenant-socket-dir <directory>` to `--tenant-vm`. This replaces the vsock
tenant listeners with `jobs.sock`, `events.sock` and `admin.sock`, each mode
0600, in a pre-created root-owned mode-0700 directory with root-owned,
non-writable-by-jobs ancestors. The job and event sockets serve the same tenant
handlers, not the ordinary unleased protocol; admin permits only cancel, drain,
resume and status. Existing live sockets, foreign nodes and symlinks are never
unlinked. The default remains vsock. See `motor-host`'s sandbox mode for the
matching admission configuration.

On Linux, `serve --backend host --tenant-vm` adds host-CID-only vsock
listeners on ports 52 (job connections) and 53 (durable lifecycle events).
On port 52 the host, after authenticating the client's job token, must write
`verified_lease` with the job ID, credential purpose and resource limits
before relaying the client's `hello`. The runner restricts operations to that
purpose and job, and matches Run's CPU, network, platform and timeout against
those limits. Admission expires at the lease's
`exp`; admitted work survives a client disconnect. The ordinary mode-0600
Unix socket and SSH hello exchange are unchanged.

Lifecycle events live in `tenant-events.json` under the runner's instance
state directory. Port 53 replays the oldest unacknowledged event and advances
only on an ack for that event's sequence. Started and terminal events are
persisted with job transitions, even while no client or event relay is open.
Tenant job units add `TasksMax=4096` and deny `AF_VSOCK` for both offline and
outbound jobs, so neither can reach the host's control sockets.
A tenant runner is root inside its VM, so it runs its privileged helpers
(setfacl, chown, chmod, systemctl, systemd-run and the network tools) directly
with sudo's reset environment instead of through `sudo -n`, and skips the sudo
grant inventory. `serve` refuses `--tenant-vm` when not running as root.
At startup the runner grants the job and cache accounts read access to the
shared Cargo registry/git, rustup and Cargo tool trees, but first walks each
tree without writing. A tree whose every entry is already readable (no
extended ACL with group and other read, or a named-user ACL entry for the
account; plus, for registry/git, a matching default ACL on every directory)
is left untouched. The tenant image ships its toolchain root-owned and
world-readable for this reason: rewriting its ACLs on the RAM overlay copies
the whole toolchain into memory and does not finish within the attach budget.

`motor-runner tenant-agent` runs as root and serves port 54, also restricted
to the host CID. A job VM handles `attach_tenant`, `status`, `job_status`,
`cancel`, `diagnostics` and `set_remote_cache_write_block`; a recovery VM
handles only `recover_workspace`. The image must provide `CARGO_HOME`
(image tools), `RUSTUP_HOME`, `HOME` and `PATH` in the agent's environment.
Fresh attachment mounts the XFS workspace disk at `/tenant`, binds the fixed
`/Users` and `/home` roots and the read-only image Cargo tools, and probes
cross-bind-mount reflinks before starting the transient
`motor-tenant-runner.service` unit. Runner options come from the boot
arguments; its state root is `/tenant/state` and Cargo home is
`/tenant/cargo-home`. Attachment sets the tenant host name and maps it in
`/etc/hosts`, but gives the VM itself no nameserver: the attach request's
resolvers are validated only, and `net` jobs get their own resolv.conf inside
their namespaces. The agent waits
`motor_protocol::TENANT_RUNNER_READINESS_WAIT` for the runner to listen; the
host's attach read deadline is derived from it with a margin.
Attachment refuses symlinks, non-root-owned directories and writable-by-others
directories in persisted mount paths, and pins bind sources with open directory
descriptors. It removes only a stale socket node and waits until the runner
socket's peer PID matches the unit's current `MainPID`. Administrative forwarding
checks the same PID binding before sending any frames.

Portable `tenant_*` tests cover the operation fence, lease matching,
admission and lifecycle replay. The ignored operator-only test
`hosted_job_cannot_open_vsock` checks that a job cannot create a vsock socket
even when the runner can. It requires a trusted tenant VM with real isolation and
AF_VSOCK support, and must not run on a shared development host.
Run it inside the provisioned tenant image as part of image qualification,
where AF_VSOCK support and the image's job-isolation setup are available.
The ordinary host isolation suite selects names containing `::isolated_`;
this guest-only qualification is deliberately separate. Its exact command is:

```sh
env -u GIT_CONFIG_COUNT -u GIT_CONFIG_KEY_0 -u GIT_CONFIG_VALUE_0 \
  cargo test -p motor-runner --lib \
  isolation::tests::hosted_job_cannot_open_vsock -- --ignored --exact
```

The tests of package installs as `motor-setup` also need a job VM: a runner that
is root, the accounts of the image, systemd, the pinned package managers and a
scratch folder on a disk that can copy files by sharing their blocks (reflinks).
They need no network:

```sh
env -u GIT_CONFIG_COUNT -u GIT_CONFIG_KEY_0 -u GIT_CONFIG_VALUE_0 \
  cargo test -p motor-runner --lib \
  isolation::tests::javascript_confined::hosted_ -- --ignored --nocapture
```

`motor-runner check-javascript-setup --tenant-vm --scratch <new folder>`, or with
`--boat-profile` added on Boat, installs one fixture for each kind of lockfile. On
a booted machine it uses `motor-setup` as well and says so in each line. During an
image build, where systemd doesn't run, it says `directly`.
