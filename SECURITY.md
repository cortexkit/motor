# Security

## Reporting a vulnerability

Report vulnerabilities privately through GitHub's private vulnerability
reporting: open <https://github.com/cortexkit/motor/security/advisories/new>,
or use **Report a vulnerability** on the repository's **Security** tab. Do not
open a public issue or pull request for a vulnerability.

Include what an attacker controls, what they gain, and how to reproduce it. A
report about job isolation is most useful with the job command, the runner
version (`motor-runner --version`), and whether the host passes the operator
isolation tests ([docs/server-gate.md](docs/server-gate.md)).

## Threat model

Motor runs commands that coding agents choose, on a build server shared by many
jobs. It treats the **command and the checkout it runs against as untrusted**:
they may be wrong, careless, or written to escape. It trusts the build server's
operator, the runner's service account, the CortexKit daemon that verifies
callers, and the credential vault that holds the SSH signing key.

The rules below are stated precisely, with their tests, in
[docs/job-isolation.md](docs/job-isolation.md),
[docs/windows-jobs.md](docs/windows-jobs.md) and
[docs/compile-cache.md](docs/compile-cache.md).

### What a Linux job is isolated from

A Linux job runs as the unprivileged `motor-job` account in a transient systemd
service with its own empty root directory, PID namespace, network namespace,
private `/tmp` and devices, no new privileges and no capabilities.

- **The runner and the host.** The job cannot read or write the runner's state,
  Git mirrors, other jobs' sandboxes, or the operator's home. Host toolchains
  and a short list of system files are visible read-only. It has no `sudo`.
- **Other workspaces.** Only its own workspace and target are writable; sibling
  checkouts it asked for are read-only. Other callers' workspaces are not
  mounted.
- **Private networks.** Linux jobs have outbound internet access by default.
  They can reach public IPv4 addresses, not the host, its gateway, private or
  link-local ranges, or other machines on the server's network. To limit jobs
  to their own loopback interface, turn off
  [`network_routing`](docs/module.md#linux-network-access).
- **The shared caches.** The Cargo registry and Git sources are mounted
  read-only. A job reaches its account's remote compile cache through a socket
  and never sees the keys. It can only read, unless the account lets its jobs
  add new entries.
- **Credentials.** Only build variables (`RUST_*`, `CARGO_*`, `NEXTEST_*` and a
  few others) cross from the caller, and names containing `TOKEN`, `SECRET`,
  `PASSWORD`, `KEY` or `CREDENTIAL` are dropped. The SSH signing key never
  leaves the vault; the job never sees it, and SSH agent forwarding is off.
- **The caller's machine.** Nothing a job writes is copied back. The caller
  receives output and a list of changed paths.
- **Runaway resources**, in part. CPUs are pinned to the job's claim, memory is
  capped, and cancel or timeout kills the whole process tree.

### What a Windows job is isolated from

A Windows job runs in its own Hyper-V virtual machine on a registered Windows
host, as a standard user without administrator rights.

- **Other jobs.** The VM starts from a new copy-on-write disk over a sealed
  image, whose hash the runner checks. The disk is deleted after the job, so
  nothing written to the system disk reaches a later job. Only the build-cache
  disk is kept, and only for later jobs of the same workspace.
- **The network.** The VM has no network device. The job can use its own
  loopback only, and a request for outbound network is refused.
- **The host.** `motor-runner` manages the VMs as a SYSTEM service. The job's
  command and Cargo run only inside the VM. On the host, the runner downloads
  the crates named in `Cargo.lock` from crates.io, checks their checksums and
  copies them into the VM.

### What is not isolated

- **The Linux kernel.** The Linux sandbox is a namespace and credential
  boundary on a shared kernel, not a virtual machine. A kernel vulnerability
  reachable by an unprivileged process escapes it. On a hosted server each Linux
  job also has its own Firecracker virtual machine, so such an escape reaches
  that VM, not the server or another job. Jobs of a runner that runs directly on
  a Linux server share its kernel.
- **Jobs in the same workspace.** A workspace persists between jobs for the
  same checkout, and so does its build output and, on Windows, its cache disk.
  A job can leave files that the next job in that workspace reads.
- **Jobs sharing `motor-job`.** All Linux jobs run as the same account.
  Separate mount and PID namespaces keep them apart, but they are not separate
  users.
- **Outbound data**, when network access is granted. A networked job can send
  anything it can read, including its workspace, to the internet.
- **Disk and CPU contention.** There is no per-job disk quota; a job can fill
  the shared filesystem while it runs. Admission refuses new work below a
  free-space floor, but does not stop a running job. When the host is
  oversubscribed, CPU sets overlap.
- **Jobs of one account, through its remote compile cache.** If an account lets
  its jobs write to the cache, each of them can add entries that the account's
  other repositories use later. It can't replace or delete an entry. See
  [compile-cache.md](docs/compile-cache.md#job-writes-to-the-remote-cache).
- **The SSH key holder.** Anyone holding the runner account's SSH access
  controls the runner: the protocol has no per-caller authorization below SSH,
  and the same socket accepts `drain` and `resume`. Caller authorization happens
  in `ck-motor`, which relies on the CortexKit daemon to verify callers.
- **Direct-job secrets.** When direct execution is enabled, each direct job
  gets a one-time secret with 256 bits of OS randomness. Its holder may attach,
  check status or cancel only that job; the original route needs no secret.
  Only the SHA-256 hash is kept in `state.json`, for the lifetime of the job,
  and fixed-length digests are compared in constant time. Invalid credentials
  and unknown job IDs receive identical refusals without runner I/O. The
  plaintext is sent only on the live submitting direct route, never in replay,
  status, runner frames or module logs. AFT is unchanged. The CLI
  saves the secret in a per-user `0700` directory under ck-motor's data root
  and prints only the job ID and secret-file path on stderr. The secret file is
  created exclusively with mode `0600`; `attach JOB_ID` discovers it by ID.
  `run --secret-file PATH` still creates a caller-selected new `0600` file.
  Default files are removed after a terminal is received, with a sweep for files
  older than the 24-hour job retention. `attach` can still read stdin or an
  explicit `--secret-file`, never argv or environment variables.
  File permissions do not protect against a hostile same-uid process that can
  read the file or process memory; this is a bearer capability, not a new user
  isolation boundary. See [direct runs](docs/module.md#direct-runs). Tests:
  `direct_secret_reattaches_replays_and_never_leaks`,
  `default_secret_file_is_private_and_attachable_by_job_id`,
  `default_secret_sweep_removes_only_expired_job_files`,
  `default_run_secret_never_reaches_output_and_attach_finds_it_by_id`,
  `default_secret_save_collision_refuses_without_printing_the_secret`,
  `secret_file_is_private_new_and_never_overwrites`,
  `attach_never_accepts_an_argv_secret_or_echoes_it`.
- **The operator and the runner account.** They are trusted. A compromise of
  either compromises every job on the server.
- **Side channels.** Jobs share CPU caches, memory bandwidth and the host's
  timing; no mitigation is attempted.

### What a job can reach, in short

| | Linux job | Windows job |
| --- | --- | --- |
| Its workspace | Read-write, at the caller's path | Read-write, under `C:\m` |
| Sibling checkouts it requested | Read-only | Copies inside the VM |
| Other workspaces, runner state, mirrors | No | No |
| Toolchains | Host's, read-only | Baseline's, read-only |
| Compile cache | The account's remote cache: read, and add entries if the account allows it | Its workspace's own cache disk, read-write |
| Network | Loopback; public IPv4 only if granted | Loopback inside the VM only |
| Caller's machine | No | No |
| Host kernel | Separated by a VM on hosted servers; shared on a direct runner | Separated by Hyper-V |

## Supported versions

Security fixes go to the `main` branch. There are no maintained release
branches.
