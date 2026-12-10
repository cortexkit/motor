# Remote Builds

Remote Builds runs your agents' build and test commands on remote machines instead of on your own computer. When an agent asks for a command to run remotely, Remote Builds takes a snapshot of the agent's checkout, sends it with the command to a Linux server, or to a Windows or macOS machine you have set up, and streams the output back as the command runs. Your files are never changed by the remote job, your computer stays free for other work, and a command is never run twice by accident: every job either ran, provably never started, or is reported as unknown so you can decide what to do.

## What it does

Remote Builds is the CortexKit module `ck-motor`, with the module id `motor`. It does these jobs for you:

- **Runs commands remotely.** It accepts a command, a working folder and a few options (CPUs, memory, timeout, network, platform), and runs the command remotely. Output streams back as it is produced.
- **Sends a snapshot of your checkout.** The job sees your committed files, your uncommitted changes, and your untracked files that Git doesn't ignore. Only the Git history the remote side doesn't already have is uploaded, so repeat jobs from the same repository upload little.
- **Places Linux jobs.** Linux jobs run on CortexKit's hosted Linux servers. Remote Builds asks CortexKit's broker for a place to run the job. On CortexKit's servers each job gets its own virtual machine. When the servers are full, a job can instead run in an overflow sandbox at a cloud provider.
- **Reaches your own Windows and macOS machines.** If you set up a Windows or macOS runner, Remote Builds reaches it over SSH. Each job runs in a fresh virtual machine on that runner.
- **Keeps jobs alive across disconnects.** A job keeps running if the connection drops. You or your agent can reattach, check its status, or cancel it.
- **Brings results back.** A finished job reports its output, its exit status, the list of files the command changed, and the files you asked for by name (`return_paths`).

Who uses it:

- **Agent Foundational Toolkit**, the agent tools, sends jobs when an agent runs a command with `runon` set. This is the most common way jobs arrive.
- **Agent Coordination** tells Remote Builds when an agent task workspace is prepared or removed.
- **You, from a terminal or script**, with `ck motor run`, once you turn on [`/admit_direct_exec`](#/admit_direct_exec).

No other module or program can start jobs.

## How to use it

### Sign in

Linux jobs run on CortexKit's hosted servers, so your computer must be signed in to your CortexKit account:

```sh
ck account login
```

Windows and macOS jobs go to runners you configure yourself; see [Set up the runner key](#set-up-the-runner-key), [`/windows_runners`](#/windows_runners) and [`/macos_runner`](#/macos_runner).

### Set up the runner key

Remote Builds signs in to your Windows and macOS runners with an Ed25519 key that is created inside the CortexKit credential vault and never leaves it: the vault signs for Remote Builds. Set it up once:

1. Create the key:

   ```sh
   ck auth mint-signing-key --id signing:ck-motor-ssh:1
   ```

   It prints the key's `public_key_hex`.

2. Let Remote Builds sign with the key and read its public key:

   ```sh
   ck auth grant --principal reserved:motor --selector-kind exact --selector signing:ck-motor-ssh:1 --operation sign
   ck auth grant --principal reserved:motor --selector-kind exact --selector signing:ck-motor-ssh:1 --operation read
   ```

3. Turn the public key into an OpenSSH line. `ck auth public-key --id signing:ck-motor-ssh:1` prints the key again at any time; pass its `public_key_hex` to:

   ```sh
   python3 -c 'import base64,struct,sys; a=b"ssh-ed25519"; k=bytes.fromhex(sys.argv[1]); print("ssh-ed25519 " + base64.b64encode(struct.pack(">I", len(a)) + a + struct.pack(">I", len(k)) + k).decode())' PUBLIC_KEY_HEX
   ```

4. Add that line to the runner account's `authorized_keys` on each Windows or macOS runner.

To replace the key, run `ck auth mint-signing-key --id signing:ck-motor-ssh:1 --replace`, update each runner's `authorized_keys`, and restart Remote Builds with `ck module restart motor`.

### Let your agents run commands remotely

With Remote Builds installed and your account signed in, agents that use Agent Foundational Toolkit can send a command to a remote machine by setting `runon` on it. You don't need to configure anything else for Linux jobs. While a job waits, the agent sees a status such as "waiting for a free Linux server" with the broker's reason, or "reconnecting to the server".

### Run a command yourself

To run commands from your own terminal or scripts, first turn on direct runs in the settings file (see [Settings](#settings)):

```jsonc
{
  "admit_direct_exec": true
}
```

Then run a command from inside a Git checkout. Everything after `--` is the command:

```sh
ck motor run -- 'cargo test 2>&1 | tail -n 20'
```

The command runs against a snapshot of the checkout that contains the current folder (or `--cwd`). Its output appears in your terminal as it is produced, and `ck motor run` exits with the command's exit status.

A single word after `--` is run as a bash command line, so pipes and redirects work inside it. Two or more words are treated as separate arguments and quoted so each one arrives unchanged:

```sh
ck motor run -- 'cargo test -p mycrate 2>&1 | grep FAILED'
ck motor run -- sh -c 'cargo test -p mycrate 2>&1 | grep FAILED'
```

### Choose CPUs, memory, time and platform

```sh
# Reserve 8 vCPUs and allow up to 30 minutes.
ck motor run --vcpus 8 --timeout 1800 -- cargo build --release

# Ask for 16 GiB of memory (needs /memory_sizes turned on).
ck motor run --memory 16 -- cargo test

# Run on your Windows runner.
ck motor run --platform windows -- cargo test
```

Without `--vcpus`, the runner's default applies. Without `--timeout`, a direct run stops after one hour. A direct run can ask for at most two hours.

### Let a job use the internet

Jobs are offline unless they ask for network. To allow a Linux job to fetch packages or tools, turn on [`/network_routing`](#/network_routing) and pass `--net`:

```sh
ck motor run --net -- cargo fetch
```

### Get files back

The remote job never changes your checkout. To bring a file the job produced back into your checkout, name it with `--return-path`, as an absolute path inside the checkout:

```sh
ck motor run --return-path "$PWD/Cargo.lock" -- cargo update -p serde
```

Agents name files to return with `return_paths`, relative to the command's working folder.

### Send environment variables

Nothing is inherited from your shell. Set build variables explicitly with `--env`:

```sh
ck motor run --env RUST_BACKTRACE=1 --env RUSTUP_TOOLCHAIN=stable -- cargo test
```

Only build variables are forwarded: names starting with `RUST_`, `CARGO_` or `NEXTEST_`, plus `RUSTFLAGS`, `RUSTDOCFLAGS`, `RUSTUP_TOOLCHAIN`, `CI`, `NO_COLOR`, `CLICOLOR` and `CLICOLOR_FORCE`. A few `CARGO_` names that point at local folders, such as `CARGO_HOME` and `CARGO_TARGET_DIR`, are not forwarded. Names containing `TOKEN`, `SECRET`, `PASSWORD`, `KEY` or `CREDENTIAL` are always refused, so secrets can't be passed in through the environment. If you name a variable that would not be forwarded, the run is refused before anything is uploaded; set that variable inside the command instead.

### Include another repository

If the build needs a neighbouring repository, send it along with `--sibling`. It is captured with the same rules as the main checkout and is read-only inside the job:

```sh
ck motor run --sibling ../shared-lib -- cargo test
```

### Reattach, check or cancel a job

When a job starts, `ck motor run` prints its job ID and the path of a secret file on stderr. If your terminal closes or the connection drops, the job keeps running. Reattach to see its output from the start and follow it to the end:

```sh
ck motor attach JOB_ID
```

Check its state without streaming:

```sh
ck motor attach JOB_ID --status
```

Stop it:

```sh
ck motor cancel JOB_ID
```

Pressing Ctrl-C while `ck motor run` or `ck motor attach` is following a job cancels the job and waits for its outcome. Pressing it a second time stops waiting and leaves the job to finish its cancellation.

### Retrying safely

Remote Builds never runs a command twice on its own. Every job ends in one of three ways:

- **It ran.** You get its exit status, or the signal, timeout or cancellation that stopped it.
- **It provably never started** ("refused before start"). Nothing ran, so it is safe to run it again. For `ck motor run` this is exit status 200.
- **The outcome is unknown.** The command may have run, and its result was lost, for example when the connection was lost and could not be recovered. For `ck motor run` this is exit status 201. Don't simply run the command again if it has side effects. First check what happened with `ck motor attach JOB_ID --status`, or reattach with `ck motor attach JOB_ID`.

Some refusals carry a hint such as `(retry after 1500 ms)`, telling you how long to wait before trying again.

### Waiting in the queue

When no machine is free, a job waits in a queue. It waits up to 30 minutes unless the request sets its own limit, however long the job's own timeout is. The timeout limits how long the command may run once it starts, not how long it waits to start. If the wait runs out, the job is refused before start, so it is safe to submit again later.

While it waits, `ck motor run` shows why on stderr, for example:

```text
ck motor run: queued: waiting for a free Linux server (the broker has no free capacity)
ck motor run: reconnecting to the server
ck motor run: queued: waiting for memory
ck motor run: started
```

On Windows and macOS, when another job of yours holds the checkout, the line can name that job, when it started and its time limit. Hosted Linux jobs from one checkout run on up to four server-side copies of the checkout. A job waits for a checkout copy only when all four are busy.

## Features

### All platforms

- **Snapshot of your checkout.** A job receives your committed files, your uncommitted changes (including deletions), and untracked files that Git doesn't ignore under your `.gitignore`, `.git/info/exclude` and global excludes file. Files Git ignores stay on your computer, unless you turn on [`/allow_named_ignored_files`](#/allow_named_ignored_files) and the caller names them. A top-level `target/` folder is never sent. Untracked Git repositories and linked worktrees inside the checkout are left out. Submodules are sent at the commit your checkout records. Nothing from `.git` is sent apart from the commits the remote side is missing: your Git configuration, hooks and index stay local.
- **Size limit.** Untracked files may total at most 2 GiB across the checkout and its siblings. Tracked files don't count toward this. A larger snapshot is refused before anything is uploaded, and the refusal names the three largest files.
- **Results.** Each job reports its output, its outcome, and the paths the command changed in the checkout. Up to 64 files named in `return_paths` come back with the result, even when the job was cancelled or reached its timeout. Returned files may total 256 KiB by default, or 10 MiB for callers that ask for larger returns, which `ck motor run` does.
- **Job history.** A finished job can be reattached or checked for 24 hours. Returned files are kept for at least an hour after the job ends, so a reattach within that hour gets them again.
- **Parallel jobs.** Hosted Linux jobs can run on up to four server-side checkout copies. Windows and macOS run one job per checkout.

### Linux

- **Where it runs.** On CortexKit's hosted Linux servers. Each job gets its own virtual machine. Inside it, the command runs in a job sandbox as an unprivileged account. When the servers are full, a job can instead run in an overflow sandbox at a cloud provider, using the same job sandbox.
- **Your sign-in.** Linux jobs need your computer to be signed in with `ck account login`.
- **Paths.** The checkout is available at the same absolute path it has on your computer. Checkouts, working folders and siblings must be under `/Users` or `/home`, including where their symlinks point.
- **Read-only source.** Your source files are sealed against edits, and `.git` is read-only. Build output, temporary files and new files are writable. A tracked file you name in `return_paths` is writable, so a job can update it and send it back.
- **Network.** Offline by default: the job can use loopback only. With network allowed (`--net`, and [`/network_routing`](#/network_routing) turned on), the job can open connections to public IPv4 addresses on the internet. Private and local network ranges and the server itself stay unreachable, inbound connections are dropped, and DNS uses a fixed resolver. Offline jobs get `CARGO_NET_OFFLINE=true`.
- **CPUs.** `--vcpus` reserves CPUs; the command can't use more than it reserved.
- **Memory.** With [`/memory_sizes`](#/memory_sizes) turned on, a job can ask for memory in whole GiB. A request no server can hold is refused before start. A job that goes over its memory is stopped and reported as killed at its own limit, so you know to ask for more next time. Size a job by its working memory: file cache is reclaimed before anything is killed.
- **Timeout.** The timeout counts from the moment the command starts. When it runs out, the whole job is stopped.
- **Disk.** There is no per-job disk quota.

### Windows

- **Where it runs.** On a Windows runner you configure in [`/windows_runners`](#/windows_runners), reached over SSH. Each job boots its own fresh virtual machine from a sealed baseline image. Nothing a job writes to the system disk reaches a later job. If you list several runners, they are tried in the order listed.
- **No network.** The job VM has no network device, so jobs can use loopback only. A request for network is refused. Cargo dependencies from crates.io listed in `Cargo.lock` are fetched by the runner before the job and given to it as a local registry.
- **Shell and account.** The command runs through Git Bash (`bash -c`) as a standard, non-administrator user. Plain tool names resolve to Git's GNU tools first; call a Windows tool by its full path when you need it.
- **Paths.** Your checkout path is mapped under `C:\m`, so `/Users/me/project` becomes `C:\m\Users\me\project`. Paths Windows can't hold (reserved names such as `CON`, names ending in a dot or space, and two paths that differ only in letter case) are refused before start. Tracked symlinks arrive as plain files holding the link target.
- **No `.git` folder.** The checkout is a plain copy of the files, so `git` commands inside the job fail. The `CK_REMOTE_SOURCE_COMMIT` environment variable names the commit. Run steps that need Git history on Linux or on your computer.
- **Build cache.** Each checkout keeps its own build-cache disk on the runner, so `target/` survives between jobs from the same checkout.
- **Memory.** The VM size is set when the runner is installed. A memory request (`--memory`, with [`/memory_sizes`](#/memory_sizes) on) picks a runner whose VM is at least that large; it does not resize the VM.
- **Exit codes.** A Windows command reports its full 32-bit exit code; a crash shows its Windows status code, such as `0xC0000005`.
- **One VM at a time.** A Windows runner runs one job VM at a time.
- **Restarts.** If the runner restarts while a job is running, that job ends with an unknown outcome.

### macOS

- **Where it runs.** On a macOS runner you configure in [`/macos_runner`](#/macos_runner), reached over SSH. The runner must be a Mac installed with motor's runner installer, which runs jobs under a dedicated `motor` account. Each job runs in a fresh macOS virtual machine cloned from a sealed image.
- **No network.** The job VM has no network adapter. A request for network is refused.
- **Paths.** The checkout appears at its own absolute path. Siblings are read-only.
- **Build disk.** Each checkout keeps its build folder on its own disk on the runner, so `target/` survives between jobs from the same checkout. Inside the job, `CARGO_TARGET_DIR` points at that disk and `target` links to it.
- **Memory.** Memory sizes aren't supported; a request that names one is refused before start.
- **Returned files.** Files returned from `target/` don't keep their executable bit yet; files elsewhere do.
- **Hosted servers.** macOS jobs always run on your own runner, never on CortexKit's servers.

## Security

### What it can reach

From your computer, Remote Builds connects to:

- **CortexKit's broker**, over HTTPS, signed in as your CortexKit account, to place Linux jobs.
- **CortexKit's hosted Linux servers**, over an encrypted connection, to send the snapshot and command and receive output. Overflow sandboxes at a cloud provider are reached through that provider's SSH proxy.
- **Your own Windows and macOS runners**, over SSH. Remote Builds checks each runner against the host key you pinned in settings and uses no other SSH configuration, keys or agents from your computer. It signs in with a key held in the CortexKit credential vault; the private key never sits on your disk.
- **The CortexKit credential vault and daemon** on your computer.
- **Git** on your computer, to read the checkout it snapshots.

A job can reach:

- **Its own snapshot.** It can't read your computer, other jobs, or other checkouts. Siblings you send are read-only.
- **No network by default.** Only loopback. On Linux, a job that asks for network (and is allowed to by [`/network_routing`](#/network_routing)) can reach public IPv4 addresses on the internet and nothing on private networks. Windows and macOS jobs never get network.
- **No secrets from your environment.** Only build variables are forwarded, and any name containing `TOKEN`, `SECRET`, `PASSWORD`, `KEY` or `CREDENTIAL` is refused.

### Who can start jobs

Only Agent Foundational Toolkit, Agent Coordination (for workspace notices only), and, if you turn on [`/admit_direct_exec`](#/admit_direct_exec), direct local callers such as `ck motor run`. Agent jobs can be followed and cancelled only by the agent tools. A direct caller can follow and cancel only jobs it started, or jobs whose secret it holds.

When `/admit_direct_exec` is on, any program running as your user on your computer counts as a direct caller, including commands your agents run in their shells.

### What it stores and where

On your computer, under the CortexKit data folder (`$XDG_DATA_HOME/cortexkit/`, or `~/.local/share/cortexkit/` when `XDG_DATA_HOME` isn't set):

- **Job records** for 24 hours: each job's state, its queue-wait limit, any pending cancellation, which session started it, and for direct runs a hash of the job's secret (never the secret itself).
- **Upload bookkeeping:** which commits each remote workspace already has, so later uploads send only what is missing.
- **Direct-run secrets:** `ck motor run` saves each job's reattach secret in its own file, readable only by you (mode `0600`, in a folder with mode `0700`), named by the job ID. Files older than 24 hours are removed the next time any `ck motor` command runs. Anyone who has a job's secret can attach to, check and cancel that job, and nothing else.

These records are marked as local to this device and are not included in CortexKit backups: a restored copy would hold stale jobs.

In the CortexKit credential vault:

- The SSH signing key for your Windows and macOS runners.
- A private key used to hash the names of your checkouts and repositories before they are sent to CortexKit's servers. If it is lost, your next job from each checkout starts in a fresh remote workspace.

On the remote side:

- The runner keeps each job's output and outcome for 24 hours, and returned files for at least an hour after the job ends, so you can reattach.
- Runners keep a copy of your repository's history and of recently used checkouts, so later jobs upload less and start faster. Windows and macOS runners also keep a build disk for each checkout.

### What needs your approval

Remote Builds doesn't ask for approval per job. Instead, everything that widens what a job or a caller can do is off until you turn it on in the settings file:

- running jobs from your terminal and scripts ([`/admit_direct_exec`](#/admit_direct_exec)),
- giving jobs internet access ([`/network_routing`](#/network_routing)),
- sending files Git ignores ([`/allow_named_ignored_files`](#/allow_named_ignored_files)),
- choosing job memory sizes ([`/memory_sizes`](#/memory_sizes)),
- using your own Windows or macOS machine ([`/windows_runners`](#/windows_runners), [`/macos_runner`](#/macos_runner)).

The credential vault controls Remote Builds' use of the runner signing key. If the vault refuses that grant, jobs to your Windows and macOS runners are refused until it is approved again; no restart is needed.

### Known limits

- **The job sandbox shares a kernel.** Inside a job's virtual machine, the sandbox is a filesystem, credential and network boundary, not a separate machine; the virtual machine is the boundary between jobs. Overflow sandboxes can be kept briefly and reused for your later jobs, so there the job sandbox is what separates one of your jobs from the next.
- **Network means exfiltration is possible.** A job allowed to use the internet can send anything it can read, including your checkout, anywhere on the internet. Only allow network for code you trust.
- **No per-job disk quota on Linux.** A job can fill its disk while it runs.
- **Direct callers are one caller.** Every `ck motor` command run by your user on one computer counts as the same caller and can read the same saved secrets. `ck motor cancel`'s check that you are in the job's checkout prevents accidents; it is not a security boundary.
- **macOS runner setup.** motor's macOS runner installer turns off FileVault and makes the dedicated `motor` account log in automatically, because Apple's virtualization needs a logged-in session. Anyone with physical access to that Mac after a restart reaches that account.

## Settings

The CortexKit daemon manages Remote Builds settings. You can edit them on the Settings page or in `motor.jsonc` in the CortexKit config folder: `~/.config/cortexkit/motor.jsonc` on macOS and Linux, and the same path inside your WSL2 Linux environment on Windows. The file is JSONC, so comments are allowed. Every setting is optional. Changes apply to new requests without a restart, except the Windows and macOS runner settings, which apply when Remote Builds restarts. An invalid change is refused and the previous settings stay in effect.

An example that turns on direct runs and network jobs, and adds a Windows runner:

```jsonc
{
  // Allow `ck motor run` from terminals and scripts.
  "admit_direct_exec": true,
  // Allow jobs that ask for internet access.
  "network_routing": true,
  "windows_runners": [
    {
      "name": "desk-pc",
      "host": "desk-pc.local",
      "user": "runner",
      "host_key": "ssh-ed25519 AAAA...",
      "instance": "windows",
      "state_root": "C:/ProgramData/MotorRunner/state"
    }
  ]
}
```

### `/admit_direct_exec`

Lets local programs that aren't agents start jobs, which is what `ck motor run`, `ck motor attach` and `ck motor cancel` need. A direct caller can follow and cancel only the jobs it started, or jobs whose secret it holds.

Default: `false`.

Turn it on if you want to run remote commands from your terminal or scripts. Leave it off if only your agents should send jobs: once it is on, any program running as your user counts as a direct caller, including commands your agents run in their shells.

### `/direct_exec_max_timeout_secs`

The longest timeout, in seconds, a direct run may ask for. Every direct run must have a timeout, because a caller that disconnects may never come back to stop it. A run with a longer timeout is refused before anything is uploaded.

Default: `7200` (two hours).

Lower it to keep direct jobs short. `ck motor run` never asks for more than 7200 seconds, so raising it does not give `ck motor run` longer jobs.

### `/network_routing`

Lets jobs that ask for outbound network access (`--net`, or the network option in an agent request) have it. When it is off, such jobs are refused before start as `network_unsupported`.

Default: `false`.

Turn it on if your builds need to download packages or tools while they run. Network is available to Linux jobs only, and only to jobs that ask for it. A job with network can send anything it can read to the internet.

### `/memory_sizes`

Lets Linux and Windows jobs ask for a memory size (`--memory`, in whole GiB). On Linux the size becomes the job's memory limit, and a size no server can hold is refused before start. On Windows it picks a runner whose VM has at least that much memory. When it is off, a job that names a size is refused before start.

Default: `false`.

Turn it on if some of your builds need more memory than the default.

### `/allow_named_ignored_files`

Lets a job include files Git ignores, when the caller names them one by one. Up to 64 ignored, untracked regular files, 16 MiB in total, may be named per job, as relative paths with forward slashes that don't pass through a symlink. Names that look like credentials are refused. Ignored files that aren't named are never sent.

Default: `false`. It applies to every project; there is no per-project override.

Turn it on if a build needs a generated or local file that your `.gitignore` excludes, such as a local configuration file. Keep it off if your ignored files might hold secrets.

### `/windows_runners`

The Windows machines Remote Builds can send Windows jobs to, in the order to try them. Each entry has:

- `name`: a unique name for the runner, made of letters, digits, `.`, `_` and `-`.
- `host`: the machine's host name or address.
- `port`: the SSH port. Default `22`.
- `user`: the runner's dedicated account on that machine.
- `host_key`: the machine's SSH host public key, as one OpenSSH line such as `ssh-ed25519 AAAA...`. Remote Builds refuses to connect if the machine presents any other key.
- `instance`: the runner instance name used when the runner was installed (letters, digits, `_` and `-`).
- `state_root`: the runner's state folder on that machine, as an absolute path or a drive-letter path with forward slashes, such as `C:/ProgramData/MotorRunner/state`.
- `max_concurrent`: how many jobs to send to this runner at once. Default `1`.

Default: empty, so Windows jobs are refused as `platform_unsupported`. Changes apply after Remote Builds restarts.

Set it when you have installed a Windows runner and want agents or `ck motor run --platform windows` to use it. The runner's account must accept Remote Builds' signing key; see [Set up the runner key](#set-up-the-runner-key). Copy `host_key` from the machine itself, not from a first connection you haven't verified.

### `/macos_runner`

The Mac Remote Builds sends macOS jobs to. It has:

- `host`: the Mac's host name or address.
- `port`: the SSH port. Default `22`.
- `user`: must be `motor`, the account motor's macOS runner installer creates.
- `host_key`: the Mac's SSH host public key, as one OpenSSH line. Remote Builds refuses to connect if the Mac presents any other key.
- `instance`: the runner instance name used when the runner was installed. It must differ from every Windows runner's `instance`.
- `state_root`: the runner's state folder on the Mac, as an absolute path.

Default: not set, so macOS jobs are refused as `platform_unsupported`. Changes apply after Remote Builds restarts.

Set it when you have installed motor's macOS runner on a Mac and want agents or `ck motor run --platform macos` to use it. The `motor` account must accept Remote Builds' signing key; see [Set up the runner key](#set-up-the-runner-key).

### `/worktree_roots`

Folders that hold your agents' short-lived task worktrees, as absolute paths. A checkout under one of these folders is treated as a task workspace: remote runners remove their copy of it after it has been idle for a while. Other checkouts, such as your main checkout, are kept longer so their jobs start warm.

Default: the folder where CortexKit agents create task worktrees, under the CortexKit data folder (`$XDG_DATA_HOME/cortexkit/`, or `~/.local/share/cortexkit/`). If neither `XDG_DATA_HOME` nor `HOME` is an absolute path, there is no default.

Change it if your agents or tools create worktrees somewhere else. It doesn't change which checkout paths are allowed: Linux jobs still need checkouts under `/Users` or `/home`.

## Commands

All commands need [`/admit_direct_exec`](#/admit_direct_exec) turned on. `ck motor help` (or `ck motor --help`) prints a summary, and each command accepts `--help`.

### `ck motor run`

Runs one command remotely against a snapshot of the Git checkout that contains the working folder, streams its output to your terminal, and exits with the command's exit status.

```text
ck motor run [OPTIONS] -- COMMAND...
```

Main options:

- `--platform linux|windows|macos`: where to run. Default `linux`.
- `--vcpus N`: vCPUs to reserve. Default: the runner's default.
- `--memory N`: memory in GiB. On Linux, the job's memory limit; on Windows, the smallest VM size to accept. Not supported on macOS. Needs [`/memory_sizes`](#/memory_sizes).
- `--timeout SECONDS`: stop the command after this long. Default 3600, at most 7200, or lower if [`/direct_exec_max_timeout_secs`](#/direct_exec_max_timeout_secs) says so.
- `--net`: allow outbound internet access (Linux only). Needs [`/network_routing`](#/network_routing).
- `--cwd PATH`: the folder to run in. Its Git checkout is the one sent. Default: the current folder.
- `--sibling PATH`: also send this neighbouring repository, read-only. Repeatable.
- `--env NAME=VALUE`: set a build variable for the job. Repeatable. Nothing is inherited from your shell.
- `--return-path PATH`: bring this file back into your checkout when the job ends. It must be an absolute path inside the checkout. Repeatable, up to 64 files.
- `--return-max-bytes N`: cap the total size of returned files. Default 10 MiB.
- `--secret-file PATH`: save the job's reattach secret in this new file instead of the default location.
- `--record-file PATH`: save the job's records (start, output, outcome) as JSON lines to this new file, readable only by you. The output may contain sensitive text.

One word after `--` is run as a bash command line; two or more words are passed as separate arguments.

If the connection drops, `ck motor run` tries to reattach for up to 60 seconds without resubmitting the job. Ctrl-C cancels the job and waits for its outcome; a second Ctrl-C stops waiting.

Exit status:

| Status | Meaning |
| --- | --- |
| The command's own code | The command exited. |
| 128 + N | Signal N killed the command. |
| 200 | Refused before start: nothing ran. The reason is printed. |
| 201 | Outcome unknown, or the connection was lost. The job ID is printed. |
| 202 | The command reached its timeout and was stopped. |
| 203 | The job was cancelled. |
| 204 | The request couldn't be built on your computer (bad arguments, or a problem with the checkout or Git). Nothing was sent. |

Example:

```sh
ck motor run --vcpus 4 --timeout 1200 --return-path "$PWD/report.xml" -- 'cargo nextest run --profile ci'
```

### `ck motor attach`

Reconnects to a job: replays its output from the start, then follows it until it ends. With `--status`, it prints the job's current state and outcome as JSON instead, and the checkout the job came from on stderr.

```text
ck motor attach JOB_ID [--secret-file PATH] [--status]
```

Main options:

- `--status`: print the state as JSON without streaming. Exits 0 while the job is still running, or with the job's exit status once it has ended.
- `--secret-file PATH`: read the job's secret from this file. Needed when the job was started with `--secret-file`.

Without `--secret-file`, `attach` uses the secret `ck motor run` saved for that job ID; if there is none, it reads one line from standard input. Secrets are never accepted as arguments or environment variables. The exit statuses are the same as for `ck motor run`, and Ctrl-C cancels the job the same way.

Example:

```sh
ck motor attach 2f6c1e4a-8d3b-4f7a-9c21-5b0e7d9a1c34 --status
```

### `ck motor cancel`

Stops a job, for example one whose `ck motor run` was killed, without resubmitting anything. It doesn't wait for the job to end; run `ck motor attach JOB_ID` afterwards to see its final output.

```text
ck motor cancel JOB_ID [--force] [--secret-file PATH]
```

Main options:

- `--secret-file PATH`: read the job's secret from this file. Needed when the job was started with `--secret-file`.
- `--force`: skip the check that you are running the command from the checkout the job came from.

It prints one line: `cancelled` when the job was stopped, or `already finished: OUTCOME` when it had already ended. Exit status 0 means the job is cancelled or had already ended; 200 means the cancel was refused; 201 means the cancel may not have arrived; 204 means bad arguments, no secret found, or a different checkout.

Example:

```sh
ck motor cancel 2f6c1e4a-8d3b-4f7a-9c21-5b0e7d9a1c34
```

## Troubleshooting

### What `ck doctor` checks

`ck doctor` checks that its program is installed and that it runs healthy.

For Remote Builds' own health report, run `ck health motor`. The report never contacts a server when you ask for it: Remote Builds checks in the background every 15 seconds, and the report shows the latest result. A typical line looks like this:

```text
my-laptop: daemon running; broker ok; sign-in: signed in; linux: available (requests accepted); windows: not set up on this machine; macos: not set up on this machine
```

It reports:

- **Daemon:** whether the module is running and connected to the CortexKit daemon.
- **Broker:** whether CortexKit's broker answers this computer.
- **Sign-in:** whether your CortexKit account is signed in on this computer.
- **Each platform** (`linux`, `windows`, `macos`): `available`, `busy` (jobs are waiting for a machine) or `unavailable`, with a reason. For Linux, "available (requests accepted)" means the broker accepts requests from this computer; it doesn't promise a free server. A platform you haven't configured says "not set up on this machine".
- **Your jobs:** how many of this computer's jobs are running or waiting for capacity on each platform. Jobs whose state couldn't be confirmed are counted separately, with a hint to check them with `ck motor attach JOB_ID --status`.

The report turns unhealthy when background checks keep failing or haven't succeeded for two minutes. When it is unhealthy, the reason comes first in the line.

### Common problems

**"sign-in: not signed in; sign in with ck", or Linux is unavailable.** Run `ck account login`, then try again.

**"broker unavailable" or "broker connection not confirmed".** Your computer can't reach CortexKit's broker. Check your network connection and try again.

**"windows: not set up on this machine" or "macos: not set up on this machine".** No runner is configured for that platform. Add [`/windows_runners`](#/windows_runners) or [`/macos_runner`](#/macos_runner) to your settings, or run the job on Linux.

**`ck motor run` is refused straight away.** Direct runs are off by default. Set [`/admit_direct_exec`](#/admit_direct_exec) to `true`.

**The job waits a long time, then is refused with `queue_wait_exceeded`.** No machine became free within the queue wait (30 minutes unless the request sets its own limit). Nothing ran, so you can submit it again. If the refusal includes a retry hint, wait that long first. If another of your jobs holds the same checkout, run the new job from a separate checkout.

**Exit status 201, or the outcome is "unknown".** The command may have run. Don't rerun it blindly: run `ck motor attach JOB_ID --status` to see what happened, or `ck motor attach JOB_ID` to follow it.

**`snapshot_failed`.** The snapshot couldn't be captured, most often because untracked files total more than 2 GiB. The refusal names the largest files. Add build output and other large files to `.gitignore`, or delete them.

**Refused because the checkout path isn't allowed.** Linux jobs need the checkout, the working folder and any siblings under `/Users` or `/home`. Move the checkout there.

**On Windows: "this checkout is on a Windows drive".** On Windows, Remote Builds works inside WSL2, and the checkout must live in the WSL file system, not on a Windows drive such as `/mnt/c`. Move it under your WSL home folder (for example `~/`) and run there.

**A linked worktree is refused.** Remote Builds needs to find the worktree's main checkout through Git. Run from the main checkout instead.

**`network_unsupported`.** The job asked for network, but [`/network_routing`](#/network_routing) is off, or the job is on Windows or macOS, where jobs never get network.

**An `--env` variable is refused.** The name isn't a forwarded build variable, or it looks like a secret. Set the variable inside the command instead, for example `ck motor run -- 'export MY_FLAG=1 && make test'`.

**`unreachable` for a Windows or macOS job.** Remote Builds couldn't complete the connection to your runner, and no command was sent, so it is safe to retry. The refusal names the runner. Check that the machine is on and reachable over SSH, that `host_key` matches the machine's current host key, and that the runner account accepts Remote Builds' signing key.

**`runner_authentication_failed`.** Remote Builds couldn't sign in to your Windows or macOS runner with its signing key from the CortexKit credential vault: the key may be missing, or the vault may have refused or not yet approved its use. Fix the vault grant; Remote Builds tries again on its own, without a restart.

**`git` fails inside a Windows job with "not a git repository".** Windows checkouts have no `.git` folder. Run Git commands on Linux or on your computer, and use `CK_REMOTE_SOURCE_COMMIT` if the build needs the commit.

**A Linux job is reported as killed at its memory limit.** The job used more memory than it was given. Ask for more with `--memory` (with [`/memory_sizes`](#/memory_sizes) on).

### Refusal reasons

A job refused before start never ran. The most common reasons:

| Reason | What it means |
| --- | --- |
| `queue_wait_exceeded` | The job waited longer than its queue-wait limit. |
| `runner_full` | No machine could take the job, or the Windows runner's VM slot was busy. |
| `unreachable` | Remote Builds couldn't reach the server or runner. |
| `snapshot_failed` | The snapshot couldn't be captured, or untracked files are over 2 GiB. |
| `workspace_key_rejected` | The checkout, working folder or a sibling path isn't allowed. |
| `network_unsupported` | The job asked for network that isn't available. |
| `platform_unsupported` | The requested platform isn't set up. |
| `request_rejected` | The request isn't allowed, for example a memory size no server can hold or a direct run without an allowed timeout. |
| `runner_authentication_failed` | Remote Builds couldn't sign in to the runner. |
| `transfer_interrupted` | The upload was cut off or stalled. |
| `runner_disk_full` | The runner is low on disk space. |
| `runner_draining` | The runner is shutting down for maintenance. |
