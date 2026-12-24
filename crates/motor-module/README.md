# motor-module (`ck-motor`)

`ck-motor` is motor's client: a reserved module of the CortexKit daemon that
admits `exec-remote/v1` callers, captures snapshots of their checkouts, and
requests broker leases for Linux, macOS and Windows jobs. The broker places
macOS and Windows jobs on registered hosts running `motor-host` in local-runner
mode. `ck-motor` presents the lease over TLS; `motor-host` checks the lease
subject against its account allowlist and relays the job to `motor-runner`.

The module also provides `ck motor run` for scripts,
`ck motor attach JOB_ID` to reconnect with a job's one-time secret, and
`ck motor cancel JOB_ID` to stop a job whose run process is gone. `ck motor list`
shows this computer's waiting and running jobs, and `ck motor cancel JOB_ID --any`
ends one that something else started.
By default, `run` saves the secret in a private file and prints only its path;
`attach JOB_ID` finds that file automatically. `--secret-file PATH` selects an
explicit file. If no default file exists, `attach` reads the secret from stdin;
it is never accepted as an argument or environment variable. See
[direct runs and reattachment](../../docs/module.md#direct-runs) for examples,
status mode, cancellation and exit codes.

- [docs/module.md](../../docs/module.md): placement, configuration, callers,
  credentials and storage.
- [docs/snapshot-contents.md](../../docs/snapshot-contents.md): what a snapshot
  contains.
- [docs/wire-protocol.md](../../docs/wire-protocol.md): the protocol to the
  runner and the rules for deciding whether a command ran.
