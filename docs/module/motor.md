# Remote Builds

Remote Builds runs build and test commands on remote machines and streams the output back to your terminal or agent. It requires a CortexKit account with Remote Builds enabled. Installing the client or signing in does not grant access to build servers.

## What it does

Remote Builds is the CortexKit module `ck-motor`, with the module id `motor`. It does these jobs for you:

- **Runs commands remotely.** It accepts a command, a working folder and a few options (CPUs, memory, timeout, network, platform), and runs the command remotely. Output streams back as it is produced.
- **Sends a snapshot of your checkout.** The job sees your committed files, your uncommitted changes, and your untracked files that Git doesn't ignore. Only the Git history the remote side doesn't already have is uploaded, so repeat jobs from the same repository upload little.
- **Places Linux jobs.** Linux jobs run on CortexKit's hosted Linux servers. Remote Builds asks CortexKit's broker for a place to run the job. On CortexKit's servers each job gets its own virtual machine. When the servers are full, a job without internet access can instead run in an overflow sandbox at a cloud provider.
- **Places Windows and macOS jobs.** Remote Builds asks CortexKit's broker for a registered host that admits your account and fits the job. It connects over pinned TLS to `motor-host` on that host; the host relays to its local runner, and each job runs in a fresh virtual machine.
- **Keeps jobs alive across disconnects.** A job keeps running if the connection drops. You or your agent can reattach, check its status, or cancel it.
- **Brings results back.** A finished job reports its output, its exit status, the list of files the command changed, and the files you asked for by name (`return_paths`).

Who uses it:

- **Agent Foundational Toolkit (AFT)** sends jobs when an agent runs a command with `runon` set.
- **You, from a terminal or script**, with `ck motor run`, once you turn on [`/admit_direct_exec`](#/admit_direct_exec).

No other module or program can start jobs.

## How to use it

### Install the client

The client runs on macOS 15 or later on Apple silicon and Intel Macs, and on Linux and Windows on x64 or Arm64. These are the computers you can submit builds from. Where a build can run depends on your account.

Remote Builds is optional. The client requires CortexKit 0.25.37 or later. CortexKit Setup offers it starting with version 0.25.66. Earlier versions of Setup do not recognize `motor`.

```sh
ck setup motor
```

### Sign in

Sign in on the computer that will submit the jobs, then check whether your account has access:

```sh
ck account login
ck health motor
```

If the check says “This account isn't enabled for Remote Builds”, signing in again with the same account won't help. A job also needs a server that accepts your account for the requested platform.

Windows and macOS jobs request `windows-x64` and `macos-arm64` leases for registered hosts. The broker selects only a host whose registration admits your account. Remote Builds connects over TLS to `motor-host` on that host and checks the public-key pin in the broker's grant. The host independently checks the lease subject against its own account allowlist before relaying the job to its local `motor-runner`. There is no SSH route or Linux-overflow fallback for Windows or macOS jobs.

If no host for the requested platform admits your account, the job is refused before upload as `platform_unsupported` with refusal detail `hosted_platform_unsupported`. If no eligible host fits the requested CPU or memory size, it is refused before upload as `request_rejected` with refusal detail `hosted_no_host_fits`, including the broker's reason and size limits when provided. Remote Builds does not retry at a smaller size or switch to another transport.

### Let your agents run commands remotely

With an enabled account, agents that use AFT can request a remote machine by setting `runon`. CortexKit selects the server. While a job waits, the agent sees a status such as "waiting for a free Linux server" or "reconnecting to the server".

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

The command runs against a snapshot of the checkout that contains the current folder (or `--cwd`). Its output appears in your terminal as it is produced. If the command succeeds but delivery is incomplete, `ck motor run` returns 205 instead of 0.

A single word after `--` is run as a bash command line, so pipes and redirects work inside it. Two or more words are treated as separate arguments and quoted so each one arrives unchanged:

```sh
ck motor run -- 'cargo test -p mycrate 2>&1 | grep FAILED'
ck motor run -- sh -c 'cargo test -p mycrate 2>&1 | grep FAILED'
```

### Choose CPUs, memory, time and platform

```sh
# Reserve 8 vCPUs and allow up to 30 minutes.
ck motor run --vcpus 8 --timeout 1800 -- cargo build --release

# Ask for 16 GiB of memory.
ck motor run --memory 16 -- cargo test

# Request a Windows job through the broker.
ck motor run --platform windows -- cargo test
```

Without `--vcpus`, the runner's default applies. Without `--timeout`, a direct run stops after one hour. A direct run can ask for at most two hours.

### Let a job use the internet

Linux jobs can download packages and tools by default. They can also send any file they can read to the internet. Two settings control access:

- [`/network_routing`](#/network_routing) decides whether Linux jobs may use the internet at all.
- [`/linux_jobs_online_by_default`](#/linux_jobs_online_by_default) gives Linux jobs access without an explicit request.

To keep jobs offline unless they request access, turn off only `/linux_jobs_online_by_default`. Agents can still request access. In the terminal, use `--net`:

```sh
ck motor run --net -- cargo fetch
```

Turn off `/network_routing` to block internet access for build commands. Remote Builds then refuses jobs that request it. To take a single job offline regardless of the settings, use `--offline` (agents can send `network: "offline"`). The server may still fetch dependencies before the command starts. Windows and macOS commands are always offline.

**Offline applies to the command.** Before it starts, the server can still download dependencies. See [Go projects](#go-projects) and [JavaScript projects](#javascript-projects).

### Tools that a build finds

A build cannot install system packages. The list of Rust versions is fixed. Tools depend on the platform and the image used for the job. **Go is not yet available on the hosted machines.** The Go instructions below apply to images built with Go support.

On Linux:

- **Rust:** 1.91.0, 1.92.0, 1.96.0, 1.99.0, 1.99.1 and 1.100.0, which is the default, and `stable`, which is 1.99.0. 1.92.0 and `stable` have no Clippy and no rustfmt. Also cargo-nextest 0.9.152, wasm-bindgen 0.2.126, worker-build 0.8.7 and wasm-opt.
- **Go:** newly built images include Go 1.27.5 and `gofmt`.
- **JavaScript:** Node.js 24.21.0, npm 11.19.0, pnpm 11.1.2 and Bun 1.4.4.
- **C and C++:** GCC, Clang, LLD, CMake, GDB, pkg-config, musl and MinGW-w64 for Windows programs.
- **Android:** OpenJDK 21, the Android SDK with platform 37.2 and build tools 37.0.0, and NDK 29.0.14206865. Overflow machines have none of these; see [Linux](#linux).
- **Libraries with headers:** among others `libssl-dev`, `libsqlite3-dev`, `libgtk-3-dev`, `libwebkit2gtk-4.1-dev`, `libwayland-dev`, `libfontconfig-dev`, `libasound2-dev`, `libncurses-dev`, `libxml2-dev`, `liblzma-dev` and `libuv1-dev`.
- **Others:** Git, Python 3, `ripgrep`, `rsync`, `curl`, `wget`, `zip`, `unzip`, `zstd`, `sqlite3`, `strace` and `xvfb`.

On Windows: Rust 1.99.0 (the default and `stable`), 1.99.1 and 1.100.0. New Windows images also include Go 1.27.5 and `gofmt`. On macOS: the same Rust versions as on Linux. New macOS images include Go 1.27.5, `gofmt` and the `x86_64-apple-darwin` target for Rust 1.100.0. You can build for Intel Macs but need an Intel Mac to test startup there.

If your project has a `rust-toolchain.toml`, write one of these versions there, with all three numbers:

```toml
[toolchain]
channel = "1.100.0"
```

`1.100` without the last number, `nightly` or a target that isn't installed can't be used: the build tries to download it and fails.

If a Linux build needs a tool of your own, run it with network access, unpack the tool below `target/` and call it by its path. `target/` stays with the checkout for the next builds. For something that only this build needs, `$TMPDIR` does as well.

### Go projects

Hosted machines do not yet have Go. On a build image that includes Go, run the usual commands from the module directory:

```sh
ck motor run -- go build ./...
ck motor run -- go test ./...
```

The build uses the installed compiler (`GOTOOLCHAIN=local`). If `go.mod` or `go.work` requires a newer version, Go reports that requirement instead of downloading a compiler.

For an offline command, the server prepares public modules from the `go.mod` that applies to the starting directory, or from the modules listed in `go.work`. Start the build in that directory rather than changing directories inside the command. The server checks each module archive and its `go.mod` against the project's `go.sum` or `go.work.sum`. It makes the verified files available through a local `GOPROXY`. It does not edit your project.

**Module names and versions can reach `proxy.golang.org`.** The server requests pinned requirements, including indirect ones, not every entry in `go.sum`. For workspaces and older dependencies, it also follows requirements in verified `go.mod` files. For example, `go mod verify` can need an older version's `go.mod` even when the build does not need its source archive. The server fetches that file only if the project has its checksum.

The server does not request the main module or a workspace member from the public proxy. If a dependency refers back to an older version of your project, setup warns instead. In that case `go mod verify` may fail offline. If a workspace member is missing, setup skips all Go downloads because it cannot identify that member by name.

For other dependencies, the server cannot tell from a name alone whether a repository is private. It does not receive your computer's `GOPRIVATE` or `GONOPROXY` settings. To avoid these requests, include the required source and `vendor/modules.txt` beside the active `go.mod` or, for a workspace, beside `go.work`. The server does not sign in to private registries.

Setup has a limit of 512 module versions, 512 MiB of downloads and three minutes, or less if the job's setup deadline comes first. If setup reaches a limit or cannot verify a required file, it warns that preparation is incomplete. A build can still use a cached copy. If the cache is empty, check the module and checksum files on your computer and include any missing entries before you submit the build again.

Go keeps compiled packages and downloaded modules under `target/.go` on the build machine. Another build can reuse them if it gets the same checkout copy. A different machine or a cleared build folder can start with an empty cache. To see the paths in a build, run `go env GOCACHE GOMODCACHE`.

### JavaScript projects

If your project has a lockfile of npm, pnpm or Bun, a Linux server installs its packages before your command starts, also for a build without network access. This installation has limits, because it runs before anybody could look at it:

- **It has no sign-in.** Packages from a private registry can't be installed.
- **Install scripts don't run.** A package that builds or downloads something after its installation is there without that part.
- **A `.pnpmfile.cjs` doesn't run.** If the lockfile was made with one, pnpm refuses the installation.

If the installation fails, your command starts without the packages. The output includes a warning with the reason. If a public package needs network access or an install script, you can install it as part of your command:

```sh
ck motor run --net -- 'pnpm install --frozen-lockfile && pnpm test'
```

### Secrets and private registries

Remote Builds has no secure way to pass a registry token to a job. Run steps that need private registry credentials on your own computer. Don't put a token in the command: your shell, your agent and the server can all keep a copy.

Keep secrets out of the files you send, too. If you enable [`/allow_named_ignored_files`](#/allow_named_ignored_files), check the patterns in `.worktreeinclude` in your project's main folder. They can include files that Git ignores, such as `.npmrc`.

The checks on `--env` and on ignored files look at names, not contents. A job can read the files it receives, and the server can keep them until it deletes its copy of the checkout.

### Get files back

The remote job itself never changes your checkout. To bring a file the job produced back into your checkout, name it with `--return-path`, as an absolute path inside the checkout:

```sh
ck motor run --return-path "$PWD/Cargo.lock" -- cargo update -p serde
```

You can go on working meanwhile. If you change or create that file while the job runs, your version stays, and the job's version is put beside it as `Cargo.lock.returned-` and the last 8 characters of the job ID. `ck motor run` says so when it happens. `ck motor attach` doesn't know what the file looked like before the job, so it leaves every local file with other contents in place this way.

AFT also keeps a file you edited while the build ran. For a stopped command, it leaves an existing local file alone without writing a second copy.

**If the server reports a full disk, check returned files before using them.** A transfer can match the file on the server even if the build stopped writing it halfway through.

After this warning, `ck motor run` and `ck motor attach` keep an existing local file even if you did not edit it. If the returned file differs, they save it beside yours, for example as `Cargo.lock.returned-1a2b3c4d`. They never overwrite an earlier copy at that name. If the local file already matches the returned file, they leave it alone. If there is no local file, they use the requested name.

If the command exited with 0 but a requested file did not reach its intended path, `ck motor run` and streaming `ck motor attach` exit with 205 and say what went wrong. If a copy was saved beside a local file, the message names it.

Agents name files to return with `return_paths`, relative to the command's working folder.

### Send environment variables

Nothing is inherited from your shell. Set build variables explicitly with `--env`:

```sh
ck motor run --env RUST_BACKTRACE=1 --env RUSTUP_TOOLCHAIN=stable -- cargo test
```

Only build variables are forwarded: names starting with `RUST_`, `CARGO_` or `NEXTEST_`, plus `RUSTFLAGS`, `RUSTDOCFLAGS`, `RUSTUP_TOOLCHAIN`, `CI`, `NO_COLOR`, `CLICOLOR` and `CLICOLOR_FORCE`. A few `CARGO_` names that point at local folders, such as `CARGO_HOME` and `CARGO_TARGET_DIR`, are not forwarded. Names containing `TOKEN`, `SECRET`, `PASSWORD`, `KEY` or `CREDENTIAL` are refused. The check looks at names, not values. Never put secrets in build variables or commands. See [Secrets and private registries](#secrets-and-private-registries).

### Use it on Windows

Start builds from an ordinary folder on a drive of your computer, such as `C:\Users\Ana\shop`. Spaces and letters such as `ü` are fine. Linked Git worktrees work too.

- **What the job sees.** A Linux or macOS job has your folder at `/Users/win-c/Users/Ana/shop`, a Windows job at `C:\m\Users\win-c\Users\Ana\shop`. Use paths relative to the working folder in your command: the command is sent exactly as you wrote it, so `C:\Users\Ana\shop` in it leads nowhere.
- **What you see.** Your own paths. A compiler error in a Linux or macOS job names `C:/Users/Ana/shop/src/main.rs`, with forward slashes, which Windows programs accept. Very rarely one path in long output keeps the job's form. Files the job writes, such as reports, contain the paths the job saw.
- **What doesn't work.** A folder on the network (`\\server\share`, also when it has a drive letter), a volume without a drive letter, and names such as `aux` or names that end in a dot or a space. The build is refused before anything is uploaded, and the message says which folder is the problem.
- **Files a build returns.** They get the access rules of the folder they are put in. Windows has no executable mark, so none is set.
- **WSL2.** Remote Builds also works inside WSL2. There, the checkout has to be in the WSL file system, not under `/mnt/c`.

### Include another repository

If the build needs a neighbouring repository, send it along with `--sibling`. It is captured with the same rules as the main checkout and is read-only inside the job:

```sh
ck motor run --sibling ../shared-lib -- cargo test
```

### Reattach, check or cancel a job

When a job starts, `ck motor run` prints its job ID and the path of a secret file on stderr. If your terminal closes or the connection drops, the job keeps running. Reattach to see its output and follow it to the end. A later attach gets the last 64 MiB of the output:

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

Pressing Ctrl-C while `ck motor run` or `ck motor attach` is following a job cancels the job and waits for its outcome. Pressing it a second time stops waiting and leaves the job to finish its cancellation. Closing the window doesn't cancel anything: the job goes on, and you can attach from another one. While `ck motor attach` waits for a `ck-motor` that is away, Ctrl-C only ends the command; the job goes on, and the command says so.

### On a server, from cron

A nightly build on a Linux server without a screen needs a little more:

1. **Keep CortexKit running** when nobody is logged in: run `loginctl enable-linger` once.
2. **Unlock the vault after each restart.** If the server's system is older than systemd 256, as on Ubuntu 22.04, the vault that keeps your sign-in has a password. After a restart, run `ck auth unlock` once and type it. Until then every build is refused with `hosted_vault_locked`.
3. **Allow direct runs** with [`/admit_direct_exec`](#/admit_direct_exec).
4. **Use the full path of `ck`** in the crontab, because cron doesn't read your shell's settings:

```text
0 2 * * *  cd ~/my-app && ~/.local/share/cortexkit/cmd/ck motor run -- cargo test
```

Let your script look at two exit statuses. With 200 nothing ran, and the message says why: the vault is locked, `ck` needs an update, or no server was free. With 201 the result is unknown; look at it with `ck motor attach JOB_ID --status` before you start the build again. The other values are in [`ck motor run`](#ck-motor-run). A computer that nobody uses needs `ck upgrade` now and then, too.

### Retrying safely

Remote Builds never runs a command twice on its own. Every job ends in one of three ways:

- **It ran.** You get its exit status, or the signal, timeout or cancellation that stopped it.
- **It provably never started** ("refused before start"). Nothing ran, so it is safe to run it again. For `ck motor run` this is exit status 200.
- **The outcome is unknown.** The command may have run, and its result was lost, for example when the connection was lost and could not be recovered. For `ck motor run` this is exit status 201. Don't simply run the command again if it has side effects. First check what happened with `ck motor attach JOB_ID --status`, or reattach with `ck motor attach JOB_ID`.

Some refusals carry a hint such as `(retry after 1500 ms)`, telling you how long to wait before trying again.

### Waiting in the queue

When no machine is free, a job waits up to 12 hours unless the request sets its own queue limit. The command's timeout starts only when the command runs. While Remote Builds is still looking for a server, a gap between checks while your computer sleeps or restarts counts as at most ten minutes of waiting.

If the wait for capacity exceeds the limit, the job is refused before start with `queue_wait_exceeded`. It is safe to submit it again later.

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
- **Results.** A job reports its outcome and any available output and changed paths. You can request up to 64 files. The default total is 256 KiB for basic transfers or 10 MiB for `ck motor run`. Servers that support larger transfers accept up to 128 MiB. A stopped job may return incomplete files or none at all.
- **Job history.** You can normally check a finished job and retrieve its last 64 MiB of output for 24 hours. Fetch returned files within one hour. [Overflow machines](#linux) have different limits. Files go back only to the folder the job came from. If you moved it, move it back before running `ck motor attach`.
- **Parallel jobs.** Hosted Linux jobs can run on up to four server-side checkout copies. Windows and macOS run one job per checkout.

### Linux

- **Where it runs.** On CortexKit's hosted Linux servers. Each job gets its own virtual machine. Inside it, the command runs in a job sandbox as an unprivileged account.
- **Overflow machines.** When the servers are full, an offline job can run at a cloud provider in the same kind of sandbox. This requires [offline settings](#let-a-job-use-the-internet). Agents can use overflow automatically. For `ck motor run`, add `--allow-spill`. Two things are different there:
  - **No Java and no Android.** An Android build that worked before can fail with a missing `ANDROID_HOME`. Start it again when the servers have room, or give it network access: builds with network never overflow.
  - **Collect the result soon.** Only your computer can fetch it. If your computer sleeps or is offline until the job's time limit plus ten minutes have passed since its start, the result, the output and the returned files are gone, and the whole time limit counts instead of the time the job needed. For a long build on a laptop, keep the laptop awake.
- **Your sign-in.** Linux jobs need your computer to be signed in with `ck account login`.
- **Paths.** The checkout is available at the same absolute path it has on your computer. Checkouts, working folders and siblings must be under `/Users` or `/home`, including where their symlinks point.
- **Read-only source.** Your source files are sealed against edits, and `.git` is read-only. Build output, temporary files and new files are writable. A tracked file you name in `return_paths` is writable, so a job can update it and send it back.
- **Network.** With internet access, which is the default, a job can open connections to public IPv4 addresses only. Private and local network ranges and the server itself stay unreachable, inbound connections are dropped, and DNS uses a fixed resolver. An offline job can use loopback only and gets `CARGO_NET_OFFLINE=true`. See [Let a job use the internet](#let-a-job-use-the-internet) for when a job is offline.
- **CPUs.** `--vcpus` reserves CPUs. On an overflow machine the command may use more than it reserved.
- **Memory.** `--memory` requests a reservation in whole GiB. A server may let a job use extra memory when available. If the server runs short, it can stop the job before the job reaches its own limit.
  - `ck motor run` reports the highest working memory it observed and the reservation, for example `peak memory observed: 17.5 GiB; reserved: 16 GiB`. The peak includes extra memory the job used. The reservation does not.
  - Use the observed peak to size the next job. Asking for much more can make it wait longer. A request that no server can meet is refused before the job starts.
- **Timeout.** The timeout counts from the moment the command starts. When it runs out, the whole job is stopped.
- **Disk.** The checkout and everything the job writes share one disk: 96 GiB on the build servers, where it stays for the checkout's next job, and about 68 GiB on an overflow sandbox. If the disk fills up, even the last lines of output can be missing. Check the warning at the end of `ck motor run`. Build fewer targets at once, or leave out Rust's debug data with `CARGO_PROFILE_DEV_DEBUG=0`.

### Windows

- **Where it runs.** On a registered Windows host selected by the broker for your account and requested size. Remote Builds connects over pinned TLS to `motor-host`, which relays the job to its local runner. Each job boots its own fresh virtual machine from a sealed baseline image. Nothing a job writes to the system disk reaches a later job. Remote Builds does not fall back to SSH or a Linux overflow sandbox.
- **No network.** The job VM has no network device, so jobs can use loopback only. A request for network is refused. Cargo dependencies from crates.io listed in `Cargo.lock` are fetched by the runner before the job and given to it as a local registry.
- **Shell and account.** The command runs through Git Bash (`bash -c`) as a standard, non-administrator user. Plain tool names resolve to Git's GNU tools first; call a Windows tool by its full path when you need it. Git Bash turns arguments that look like paths into Windows paths, including switches such as `/c`, so `cmd /c "..."` opens an empty `cmd` instead of running the command. Write `cmd //c "..."`, prefix the command with `MSYS_NO_PATHCONV=1`, or use `pwsh -NoProfile -Command "..."`.
- **Paths.** Your checkout path is mapped under `C:\m`, so `/Users/me/project` becomes `C:\m\Users\me\project`. Paths Windows can't hold (reserved names such as `CON`, names ending in a dot or space, and two paths that differ only in letter case) are refused before start. Tracked symlinks arrive as plain files holding the link target.
- **No `.git` folder.** The checkout is a plain copy of the files, so `git` commands inside the job fail. The `CK_REMOTE_SOURCE_COMMIT` environment variable names the commit. Run steps that need Git history on Linux or on your computer.
- **Build cache.** Each checkout keeps its own build-cache disk on the runner, so `target/` survives between jobs from the same checkout.
- **Memory.** The VM size is set when the runner is installed. A memory request (`--memory`) asks the broker for a host whose VM meets that size; it does not resize the VM.
- **Exit codes.** A Windows command reports its full 32-bit exit code; a crash shows its Windows status code, such as `0xC0000005`. An exit status on your computer has room only for codes up to 255, so `ck motor run` ends with status 1 for a larger one and prints the full code.
- **One VM at a time.** A Windows runner runs one job VM at a time.
- **Restarts.** If the runner restarts while a job is running, that job ends with an unknown outcome.

### macOS

- **Where it runs.** On a registered macOS host selected by the broker for your account and requested size. Remote Builds connects over pinned TLS to `motor-host`, which relays the job to its local runner. Each job runs in a fresh macOS virtual machine cloned from a sealed image. Remote Builds does not use SSH or Linux overflow sandboxes for macOS jobs.
- **No network.** The job VM has no network adapter. A request for network is refused.
- **Paths.** The checkout appears at its own absolute path. Siblings are read-only.
- **Build disk.** Each checkout keeps its build folder on its own disk on the runner, so `target/` survives between jobs from the same checkout. Inside the job, `CARGO_TARGET_DIR` points at that disk and `target` links to it.
- **Memory.** A request may ask for up to 6144 MiB. The lease requests 4 vCPUs, the VM's fixed size, whatever the request asks for, and 6144 MiB for an omitted or fitting memory request; the memory request does not resize the VM. Larger memory requests are refused before upload.
- **Returned files.** Files returned from `target/` don't keep their executable bit yet; files elsewhere do.

## Security

### What it can reach

On a company network, Remote Builds goes through the proxy from `HTTPS_PROXY` or from your computer's network settings (macOS and Windows). The proxy has to allow connections to CortexKit's broker and to the build servers, whose encrypted connections it can't inspect. Overflow sandboxes are then left out.

From your computer, Remote Builds connects to:

- **CortexKit's broker**, over HTTPS, signed in as your CortexKit account, to place every job. When a company network or an antivirus program inspects this connection, Remote Builds accepts its certificate if your computer's own certificate list has it.
- **CortexKit's hosted Linux servers**, over pinned TLS to `motor-host`, to send the snapshot and command and receive output. Overflow sandboxes at a cloud provider are reached through that provider's SSH proxy.
- **Registered Windows and macOS hosts**, over pinned TLS to `motor-host`, using the endpoint and public-key pin in the broker's grant. The host checks the signed lease and its own account allowlist before relaying the job to its local runner. Remote Builds does not use SSH for these jobs.
- **The CortexKit credential vault and the CortexKit service** on your computer.
- **Git 2.34 or newer** on your computer, to read the checkout it snapshots. Ubuntu 22.04 and Debian 12 have a new enough one.

A job can reach:

- **Its own snapshot.** It can't read your computer, other jobs, or other checkouts. Siblings you send are read-only.
- **The internet, on Linux.** By default, Linux jobs can reach public IPv4 addresses on the internet and nothing on private networks. With [`/linux_jobs_online_by_default`](#/linux_jobs_online_by_default) off, only jobs that ask can. With [`/network_routing`](#/network_routing) off, none can. Offline jobs reach only loopback. Windows and macOS jobs are always offline.
- **Build variables.** Only selected names are allowed. A job can read everything you send in their values.

### Who can start jobs

Only AFT and, if you turn on [`/admit_direct_exec`](#/admit_direct_exec), direct local callers such as `ck motor run`. Only AFT can follow an agent's job. A direct caller can follow only jobs it started, or jobs whose secret it holds.

A direct caller can also end any job of this computer that waits or runs, with [`ck motor cancel --any`](#ck-motor-cancel). It needs no secret and doesn't see the job's command or output.

Any program running as your user can list this computer's waiting and running jobs with [`ck motor list`](#ck-motor-list), also when `/admit_direct_exec` is off. The list shows no job's command or output, and it can't start or end anything.

When `/admit_direct_exec` is on, any program running as your user on your computer counts as a direct caller, including commands your agents run in their shells.

### What it stores and where

On your computer, under the CortexKit data folder (`~/.local/share/cortexkit` on macOS and Linux, `%LOCALAPPDATA%\cortexkit` on Windows, or `cortexkit` in `$XDG_DATA_HOME` when that is set):

- **Job records** for 24 hours: each job's state, its queue-wait limit, any pending cancellation, which session started it, whether `ck motor cancel --any` was used on it, and for direct runs a hash of the job's secret (never the secret itself).
- **A history of builds** for 30 days: for each build the name of its project's folder, the platform, its size, who asked for it, when it ran, for how long, and how it ended. It holds no commands and no output.
- **Upload bookkeeping:** which commits each remote workspace already has, so later uploads send only what is missing.
- **Direct-run secrets:** `ck motor run` saves each job's reattach secret in its own file, readable only by you, named by the job ID. Files older than 24 hours are removed the next time any `ck motor` command runs. Anyone who has a job's secret can attach to, check and cancel that job, and nothing else.

These records are marked as local to this device and are not included in CortexKit backups: a restored copy would hold stale jobs.

In the CortexKit credential vault:

- A private key used to hash the names of your checkouts and repositories before they are sent to CortexKit's servers. If it is lost, your next job from each checkout starts in a fresh remote workspace.

On the remote side:

- Registered servers retain a job's outcome and up to 64 MiB of output for 24 hours. Fetch returned files within one hour. See [Linux](#linux) for the shorter recovery window on overflow machines.
- Runners keep copies of your repository history, checkouts and build files for reuse. After 30 days without use, repository copies are eligible for removal. A server can discard an idle checkout sooner if it needs the space.

### What needs your approval

Remote Builds doesn't ask for approval per job. These permissions are off by default:

- running jobs from your terminal and scripts ([`/admit_direct_exec`](#/admit_direct_exec)),
- sending files Git ignores ([`/allow_named_ignored_files`](#/allow_named_ignored_files)).

Internet access for Linux jobs is on by default. To restrict it, turn off one of these settings:

- [`/linux_jobs_online_by_default`](#/linux_jobs_online_by_default): only jobs that ask get internet access,
- [`/network_routing`](#/network_routing): no job gets it.

With Settings protection on, turning either of them back on needs your approval.

### Known limits

- **The job sandbox shares a kernel.** Inside a job's virtual machine, the sandbox is a filesystem, credential and network boundary, not a separate machine; the virtual machine is the boundary between jobs. Overflow sandboxes can be kept briefly and reused for your later jobs, so there the job sandbox is what separates one of your jobs from the next.
- **Online jobs can send your files to the internet.** This includes your checkout. Before running code you don't trust, turn off [`/network_routing`](#/network_routing).
- **A Linux job can fill its disk while it runs.** The disk belongs to that checkout, so other checkouts aren't affected.
- **Direct callers are one caller.** Every `ck motor` command run by your user on one computer counts as the same caller and can read the same saved secrets. `ck motor cancel`'s check that you are in the job's checkout prevents accidents; it is not a security boundary.
- **Any direct caller can end any job of this computer.** `ck motor cancel --any` needs no secret, so every program that runs as your user can end a job that an agent or another program started. In the shell of an agent's worker the command refuses to run, which prevents mistakes and not misuse. The caller of the job is told that `ck motor cancel --any` ended it, but not who used it.

## Settings

The CortexKit service manages Remote Builds settings. You can edit them on the Settings page or in `motor.jsonc` in the CortexKit settings folder: `~/.config/cortexkit` on macOS and Linux, `%APPDATA%\cortexkit` on Windows. The file is JSONC, so comments are allowed. Every setting is optional. Changes apply to new requests without a restart. An invalid change is refused and the previous settings stay in effect.

An example that turns on direct runs and gives Linux jobs internet access only when they ask:

```jsonc
{
  // Allow `ck motor run` from terminals and scripts.
  "admit_direct_exec": true,
  // Keep Linux jobs offline unless they ask for internet access.
  "linux_jobs_online_by_default": false
}
```

### `/admit_direct_exec`

Lets local programs that aren't agents start jobs, which is what `ck motor run`, `ck motor attach` and `ck motor cancel` need. A direct caller can follow only the jobs it started, or jobs whose secret it holds. It can end every job of this computer. [`ck motor list`](#ck-motor-list) works without this setting.

Default: `false`.

Turn it on if you want to run remote commands from your terminal or scripts. Leave it off if only your agents should send jobs: once it is on, any program running as your user counts as a direct caller, including commands your agents run in their shells.

### `/direct_exec_max_timeout_secs`

The longest timeout, in seconds, a direct run may ask for. Every direct run must have a timeout, because a caller that disconnects may never come back to stop it. A run with a longer timeout is refused before anything is uploaded.

Default: `7200` (two hours).

Lower it to keep direct jobs short. `ck motor run` never asks for more than 7200 seconds, so raising it does not give `ck motor run` longer jobs.

### `/cancel_other_checkout_requires_force`

By default, `ck motor cancel` requires `--force` when you run it outside the checkout that submitted the job. Turn this off to skip that check. It does not change the separate `--any` option.

Default: `true`.

### `/network_routing`

Allows Linux jobs to use the internet. While it is on, a job that asks for internet access (`--net`, or `network: "outbound"` in an agent request) gets it, and [`/linux_jobs_online_by_default`](#/linux_jobs_online_by_default) decides about jobs that don't specify a network mode.

When it is off, no job gets internet access, even if `/linux_jobs_online_by_default` is on. A job that asks is refused before start as `network_unsupported`, and the refusal names this setting. A job that doesn't ask runs offline.

Default: `true`. All four safety levels (Open, Balanced, Careful and Locked) have it on.

With Settings protection on, enabling this setting needs your approval. Windows and macOS jobs are always offline.

### `/linux_jobs_online_by_default`

Gives internet access to Linux jobs that don't ask for it. It has an effect only while [`/network_routing`](#/network_routing) is on.

When it is off and `/network_routing` is on, a job gets internet access only if it asks, with `--net` or the network option in an agent request. Every other Linux job is offline: it can use loopback only and gets `CARGO_NET_OFFLINE=true`.

Default: `true` (Open and Balanced). Careful and Locked set it to `false`.

With Settings protection on, enabling this setting needs your approval. Only offline jobs can use [overflow machines](#linux).

### `/memory_sizes`

Lets Linux, Windows and macOS jobs ask for a memory size (`--memory`, in whole GiB). On Linux the size is a requested reservation, not the job's hard limit. A size no server can hold is refused before start. On Windows it asks for a host whose VM meets the requested size. On macOS, a request may ask for up to 6144 MiB and uses the fixed-size VM. When it is off, a job that names a size is refused before start, and the refusal names this setting.

Default: `true`.

Turn it off if every job should get the default memory size.

### `/allow_named_ignored_files`

Lets a job include files Git ignores, when the caller names them one by one. Up to 64 ignored, untracked regular files, 16 MiB in total, may be named per job, as relative paths with forward slashes that don't pass through a symlink. Names that look like credentials are refused. Ignored files that aren't named are never sent.

Default: `false`. It applies to every project; there is no per-project override.

Turn it on if a build needs a generated or local file that your `.gitignore` excludes, such as a local configuration file. Keep it off if your ignored files might hold secrets.

### `/worktree_roots`

Folders that hold your agents' short-lived task worktrees, as absolute paths. A checkout under one of these folders is treated as a task workspace. Runners can remove idle copies of these checkouts sooner. Any checkout can lose its cached build files when the server needs space.

Default: the folder where CortexKit agents create task worktrees, under the [CortexKit data folder](#what-it-stores-and-where). If ck-motor can't find that folder, there is no default.

Change it if your agents or tools create worktrees somewhere else. It doesn't change which checkout paths are allowed: Linux jobs still need checkouts under `/Users` or `/home`.

## Commands

[`ck motor list`](#ck-motor-list) always works. The other commands need [`/admit_direct_exec`](#/admit_direct_exec) turned on; while it is off, they are refused, and the refusal names the setting and says how to turn it on. `ck motor help` (or `ck motor --help`) prints a summary, and each command accepts `--help`.

### `ck motor run`

Runs one command remotely against a snapshot of the Git checkout that contains the working folder, streams its output to your terminal, and reports the result with the exit status below.

```text
ck motor run [OPTIONS] -- COMMAND...
```

Main options:

- `--platform linux|windows|macos`: where to run. Default `linux`.
- `--vcpus N`: vCPUs to reserve. Default: the runner's default.
- `--memory N`: memory in GiB. On Linux, the amount to reserve; on Windows, the smallest VM size to accept; on macOS, up to 6 GiB (6144 MiB), without resizing the VM. Refused if you turned off [`/memory_sizes`](#/memory_sizes).
- `--timeout SECONDS`: stop the command after this long. Default 3600, at most 7200, or lower if [`/direct_exec_max_timeout_secs`](#/direct_exec_max_timeout_secs) says so.
- `--queue-wait SECONDS`: how long to wait for a server before refusing the job. Default 43200 (12 hours). Waiting does not use up the command's timeout.
- `--net`: ask for outbound internet access (Linux only). Needed only if [`/linux_jobs_online_by_default`](#/linux_jobs_online_by_default) is off. Refused if [`/network_routing`](#/network_routing) is off.
- `--offline`: run this Linux command without internet access, whatever the settings say. Cannot be combined with `--net`. Has no effect on Windows or macOS.
- `--cwd PATH`: the folder to run in. Its Git checkout is the one sent. Default: the current folder.
- `--sibling PATH`: also send this neighbouring repository, read-only. Repeatable.
- `--env NAME=VALUE`: set a build variable for the job. Repeatable. Nothing is inherited from your shell.
- `--return-path PATH`: bring this file back into your checkout when the job ends. It must be an absolute path inside the checkout. Repeatable, up to 64 files.
- `--return-max-bytes N`: cap the total size of returned files. Default 10 MiB, up to 128 MiB on servers that support it.
- `--secret-file PATH`: save the job's reattach secret in this new file instead of the default location.
- `--record-file PATH`: save the job's records (start, output, outcome) as JSON lines to this new file, readable only by you. The output may contain sensitive text.

One word after `--` is run as a bash command line; two or more words are passed as separate arguments.

If the connection drops, `ck motor run` tries to reattach for up to 10 minutes without resubmitting the job. Ctrl-C cancels the job and waits for its outcome; a second Ctrl-C stops waiting.

Exit status:

| Status | Meaning |
| --- | --- |
| The command's own code | The command exited. |
| 128 + N | Signal N killed the command. |
| 200 | Refused before start: nothing ran. The reason is printed. |
| 201 | Outcome unknown, or the connection was lost. The job ID is printed. Also when the job has ended, but its output can't be fetched for now; the message then says how the job ended. |
| 202 | The command reached its timeout and was stopped. |
| 203 | The job was cancelled. |
| 204 | The request couldn't be built on your computer (bad arguments, or a problem with the checkout or Git). Nothing was sent. |
| 205 | The command exited with 0, but a requested file did not reach its intended path or the runner reported missing Linux job output. Check what the command did before running it again. |

If the job reaches its disk limit, `ck motor run` and `ck motor attach` warn that output and files may be incomplete. A full disk alone does not change the exit status. If the runner reports missing output, the warning includes the command's original exit code. A nonzero code stays the same. `ck motor attach --status` still reports the original result.

When a command ends with a pipe, its exit status is the one of the pipe's last part. So `cargo test | tail` ends with 0 even when the tests failed. If the status is 0 but another part of the last pipe failed, `ck motor run` and `ck motor attach` say so in one line at the end, with the exit code of each part in order:

```text
ck motor run: a part of the last pipe failed: 1, 0
```

The pipe warning does not change the exit status. For a script, put `set -o pipefail` at the start of the command: the status is then not 0 when a part of a pipe fails. The codes are also in the JSON of `ck motor attach --status`, as `pipestatus` in `terminal`, and in the file of `--record-file`.

This covers only the last pipe, and only if nothing runs after it:

- A pipe that something follows isn't checked: `cargo test | tail; echo done` says nothing.
- With several pipes, only the last one is checked.
- A command that uses `exec` or sets its own `EXIT` trap isn't checked, and neither is a job that was stopped.
- An older server may not report the parts.

So no line doesn't mean that every part passed. A part can also end with 141 only because the next part stopped reading, as in `cargo test | head`.

Example:

```sh
ck motor run --vcpus 4 --timeout 1200 --return-path "$PWD/report.xml" -- 'cargo nextest run --profile ci'
```

### `ck motor attach`

Reconnects to a job: replays its output, or the last 64 MiB of a longer one, then follows it until it ends. With `--status`, it prints the job's current state and outcome as JSON instead, and the checkout the job came from on stderr.

```text
ck motor attach JOB_ID [--secret-file PATH] [--status]
```

Main options:

- `--status`: print the state as JSON without streaming or fetching files. Exits 0 while the job is still running, or with the job's exit status once it has ended.
- `--secret-file PATH`: read the job's secret from this file. Needed when the job was started with `--secret-file`.

`JOB_ID` can also be the first 13 characters or more of a job ID, as [`ck motor list`](#ck-motor-list) shows them. If several jobs of this computer fit, `attach` lists them and does nothing else. The same goes for `ck motor cancel`.

Without `--secret-file`, `attach` uses the secret `ck motor run` saved for that job ID; if there is none, it reads one line from standard input. Secrets are never accepted as arguments or environment variables. The exit statuses are the same as for `ck motor run`, and Ctrl-C cancels the job the same way.

Example:

```sh
ck motor attach 2f6c1e4a-8d3b-4f7a-9c21-5b0e7d9a1c34 --status
```

### `ck motor cancel`

Stops a job, for example one whose `ck motor run` was killed, without resubmitting anything. It doesn't wait for the job to end; run `ck motor attach JOB_ID` afterwards to see its final output.

```text
ck motor cancel JOB_ID [--force] [--secret-file PATH]
ck motor cancel JOB_ID --any
```

Main options:

- `--secret-file PATH`: read the job's secret from this file. Needed when the job was started with `--secret-file`.
- `--force`: skip the check that you are running the command from the checkout the job came from.
- `--any`: end a job that something else on this computer started, such as an agent. It needs no secret and works from any folder.

It prints one line: `cancelled` when the job was stopped, or `already finished: OUTCOME` when it had already ended. Exit status 0 means the job is cancelled or had already ended; 200 means the cancel was refused; 201 means the cancel may not have arrived; 204 means bad arguments, no secret found, or a different checkout.

Example:

```sh
ck motor cancel 2f6c1e4a-8d3b-4f7a-9c21-5b0e7d9a1c34
```

`JOB_ID` can also be the first 13 characters or more of a job ID, as [`ck motor list`](#ck-motor-list) shows them.

With `--any`, the command ends the job whether it waits, uploads, prepares or runs. It prints one line that names the project, the folder and what the job was doing:

```text
cancelled: my-app (~/work/my-app), was waiting for a macOS server for 41 min
```

If the job had already ended, the line says so with the outcome: `already finished: my-app (~/work/my-app), exit 0 (job_id=…)`. Exit status 0 means the job is cancelled or had already ended; 200 means it couldn't be cancelled, with the reason on stderr; 204 means bad arguments, or that a worker of an agent ran the command.

Whoever waits for the job gets the usual cancelled outcome, with the text "ended with `ck motor cancel --any` on this computer".

### `ck motor list`

Shows the jobs of this computer that wait, upload or run, whoever started them. It reads only Remote Builds' own records and asks no server. It works without [`/admit_direct_exec`](#/admit_direct_exec).

```text
ck motor list [--platform linux|windows|macos] [--json]
```

Jobs that have a server come first. The waiting ones follow, grouped by platform, in the order of their place, and last the ones whose files are still being copied:

```text
JOB            STATE    PLACE  PLATFORM  PROJECT  FOR     LIMIT  FOLDER         REASON
01a2a1b2-3c4d  running  -      linux     my-app   39 min  1 h    ~/work/my-app
01a2a1b4-0011  waiting  1      macos     my-lib   41 min  1 h    ~/work/my-lib  waiting for a free macOS server
```

- **JOB:** the first 13 characters of the job ID. `ck motor attach` and `ck motor cancel` accept them. Builds whose job IDs start with the same 13 characters show their whole job IDs.
- **STATE:** `copying`, when its files are being copied on this computer and it isn't in the line yet; `waiting`; `uploading`, when it has a server and its files are being sent; `preparing`, when its checkout is being set up on the server; `running`; or `returning`, when its command has ended and the files it returns are on their way.
- **PLACE:** the job's place among this computer's waiting jobs for the same platform; 1 is next. Jobs of other people, and your own jobs on other computers, aren't counted, so 1 doesn't mean that the next free server is yours.
- **PROJECT** and **FOLDER:** the name of the repository's folder, and the checkout the job came from.
- **FOR:** how long the job has been in that state. A waiting job counts from when it was asked for.
- **LIMIT:** how long its command may run.
- **REASON:** why a waiting job waits, and when it gives up if no server becomes free. While it waits for an earlier job on its own checkout, its waiting time stands still and no end is shown. AFT jobs wait up to 12 hours. For `ck motor run` the limit is `--queue-wait`, or 12 hours without it.

The list never shows a job's command, output or environment, and it says nothing about servers or how many jobs wait elsewhere. When there is nothing to show, it prints `No builds are waiting or running.`

`--json` prints one object instead, with every job in `builds`:

```json
{"builds":[{"job_id":"01a2a1b4-0011-7000-8000-000000000002","state":"waiting","platform":"macos","project":"my-lib","folder":"/home/me/work/my-lib","asked_at_ms":1798000000000,"since_ms":1798000000000,"time_limit_s":3600,"first":false,"reason":"waiting for a free macOS server","gives_up_at_ms":1798043200000,"place":1}]}
```

`folder` is the full path. `asked_at_ms` and `since_ms` are Unix times in milliseconds: when the job was asked for, and when its state began. A value that isn't known is `null`, and `reason` is `null` unless the job waits. `first` is for CortexKit's own use and is `false` for your jobs. `gives_up_at_ms` is when a waiting job gives up, or `null` while its waiting time stands still. Only a waiting job has `place`. An empty list is `{"builds":[]}`.

Exit status 0 means the list was printed, also when it is empty; 200 means Remote Builds couldn't answer, with the reason on stderr; 204 means bad arguments.

## Troubleshooting

### What `ck doctor` checks

`ck doctor` checks that its program is installed and that it runs healthy. It also reports when Remote Builds lost the main file of its job store. Remote Builds then starts with a new store and no longer knows the earlier jobs of this computer. It keeps what was left in a folder beside the store. `ck doctor` names that folder until you delete it.

For Remote Builds' own health report, run `ck health motor`. It shows one sentence: "Running normally", or why no build can start now and what you can do. The app shows the same sentence. A build that waits for a free server is normal and isn't mentioned here.

The report never contacts a server when you ask for it. Remote Builds checks your jobs in the background every 15 seconds and your account every five minutes, and the report shows the latest result. So after you signed in or unlocked the vault, the sentence can stay for up to five minutes. Builds start before that.

`ck health motor --verbose` adds the details. A typical line looks like this:

```text
my-laptop: CortexKit service running; broker ok; sign-in: signed in; linux: available (requests accepted); windows: available (requests accepted); macos: available (requests accepted)
```

The details are:

- **CortexKit service:** whether the module is running and connected to it. In the report's JSON it is called `daemon`.
- **Broker:** whether CortexKit's broker answers this computer.
- **Sign-in:** whether your CortexKit account is signed in on this computer.
- **Each platform** (`linux`, `windows`, `macos`): `available`, `busy` (jobs are waiting for a machine) or `unavailable`, with a reason. On every platform, "available (requests accepted)" means the broker accepts this computer's CortexKit account credentials. It does not mean that capacity is available. If your account isn't enabled for Remote Builds at all, each platform is unavailable and the reason says so; another CortexKit account of yours may be enabled. A current placement or capacity wait from this computer makes that platform busy.
- **Your jobs:** how many of this computer's jobs are running or waiting for capacity on each platform. Jobs whose state couldn't be confirmed are counted separately, with a hint to check them with `ck motor attach JOB_ID --status`.

Just after a start, the sign-in can read "not confirmed yet; checking" for up to 40 seconds. You don't need to do anything.

The report turns unhealthy when background checks keep failing or haven't succeeded for two minutes. When it is unhealthy, the reason comes first in the line.

### Common problems

**"This account isn't enabled for Remote Builds".** The client is installed, but this account has no server access. Reinstalling the client won't change that. If you have another account with access, use `ck account login` to switch.

**"Builds need a CortexKit account", or `hosted_account_auth_required`.** Sign in with `ck account login`.

**`hosted_account_not_found`.** Remote Builds does not have permission to use your account. The vault checks this permission before it checks whether you are signed in. Signing in again does not grant permission. Check that you installed the official Remote Builds package, then run `ck health motor`.

**"the vault is locked since this computer started", or `hosted_vault_locked`.** Your sign-in is fine. On a computer without an open keyring, the vault that keeps it has a password, which somebody has to type after each restart. Run `ck auth unlock`. Builds that already wait in line go on then. See [On a server, from cron](#on-a-server-from-cron).

**"The build servers can't be reached", or "broker unavailable" in the details.** Your computer can't reach CortexKit's broker. Check your network connection and try again.

**`hosted_platform_unsupported` or `hosted_no_host_fits`.** The broker could not place the requested platform for your account, or no eligible host fits the requested size. These refusals happen before upload. The detail retains the broker's reason and size limits when provided. Remote Builds does not retry at a smaller size or fall back to SSH.

**`ck motor run` or `ck motor cancel --any` is refused straight away.** Direct runs are off by default, and the refusal says so with `motor_direct_refused`. Set [`/admit_direct_exec`](#/admit_direct_exec) to `true`.

**A build can't use your project's Rust version.** The output says that a toolchain can't be downloaded or isn't installed. The servers have a fixed list of versions, and a build can't add others. Write one of them into `rust-toolchain.toml`: see [Tools that a build finds](#tools-that-a-build-finds).

**"command not found", or `ANDROID_HOME` is missing.** The server doesn't have that tool. See [Tools that a build finds](#tools-that-a-build-finds). If the same build worked an hour ago, it probably ran on an [overflow machine](#linux) this time. That happens only to jobs without internet access.

**`hosted_connect_failed`, with "No connection gets through to the build server".** Nothing ran. Your computer reaches CortexKit, but not the server at the address that the sentence names. On macOS, if the server is on the local network, first check that CortexKit is allowed under System Settings, Privacy & Security, Local Network. Many offices and hotels let only web pages through. Ask the network's administrator to allow connections to that server and port; there is more than one build server, so port 8443 for all of them is the simplest rule. Another network, such as your phone's, shows whether that's the reason.

**`hosted_connect_failed` or `hosted_broker_unreachable`, with a sentence about the proxy.** Nothing ran. The sentence says what your company's proxy did: it didn't answer, wants a sign-in, or refused a server. If it refused one, ask its administrator to allow the server and port that the sentence names.

**`hosted_clock_behind`.** Nothing ran. This computer's clock is more than a minute behind, so it takes a new permission from the broker for one from the future. Set the clock to the right time, then start the job again. Signing in again doesn't help.

**`hosted_client_too_old`.** Nothing ran. The build servers no longer understand the Remote Builds on this computer. Run `ck upgrade`, then start the job again. Signing in again doesn't help. Computers that nobody uses, such as a server with nightly builds, need the update too.

**`hosted_spki_mismatch`.** Nothing ran. Remote Builds knows each build server by its key, and what answered had another one. Usually a proxy or a firewall of your company opens encrypted connections to look inside. Ask its administrator to let the server and port that the sentence names through without inspecting them; there is more than one build server, so connections to port 8443 are the simplest rule.

**The job waits a long time, then is refused with `queue_wait_exceeded`.** No machine became free within the queue wait (12 hours unless the request sets its own limit). Nothing ran, so you can submit it again. If the refusal includes a retry hint, wait that long first. If another of your jobs holds the same checkout, run the new job from a separate checkout.

**Exit status 201, or the outcome is "unknown".** The command may have run. Don't rerun it blindly: run `ck motor attach JOB_ID --status` to see what happened, or `ck motor attach JOB_ID` to follow it.

**`result not fetched yet`.** The build has ended or should have, but its server turns your computer away for now, for example just after the server itself restarted. Don't start the build again: Remote Builds keeps asking, and calls the result lost only if the server still refuses after at least an hour. You can close the window meanwhile and get the result later with `ck motor attach JOB_ID`.

**`snapshot_failed`.** If the branch has no commits, make a first commit in the checkout named in the message. This can be a sibling project. If untracked files total more than 2 GiB, the refusal names the largest files. Exclude build output with `.gitignore`.

**Refused because the checkout path isn't allowed.** Linux jobs need the checkout, the working folder and any siblings under `/Users` or `/home`. Move the checkout there. Spaces and letters such as `ü` are fine, but a Linux job can't run in a folder whose path has a colon, a quotation mark, an apostrophe or a backslash. On Windows, the checkout has to be on a drive of your computer with a drive letter, not on the network; see [Use it on Windows](#use-it-on-windows).

**In WSL2: "this checkout is on a Windows drive".** Inside WSL2 the checkout must live in the WSL file system, not on a Windows drive such as `/mnt/c`. Move it under your WSL home folder (for example `~/`) and run there, or run `ck motor` in Windows itself.

**A linked worktree is refused.** Remote Builds needs to find the worktree's main checkout through Git. Run from the main checkout instead.

**`network_unsupported`.** Usually the job asked for internet access, but [`/network_routing`](#/network_routing) is off, or the job is on Windows or macOS, where jobs never get it. If the setting is the reason, the refusal names it. Turn it on, or run the command offline. A Linux job that is online by default is refused with this reason too if its server can't give it internet access; use `--offline` if it can run without internet access.

**"memory_sizes is disabled".** The job asked for a memory size, but [`/memory_sizes`](#/memory_sizes) is off. Set it to `true`, or run the job without a memory size.

**An `--env` variable is refused.** If the name isn't a forwarded build variable, set it inside the command instead, for example `ck motor run -- 'export MY_FLAG=1 && make test'`. If it looks like a secret, don't do that: see [Secrets and private registries](#secrets-and-private-registries).

**`unreachable` for a Windows or macOS job.** Remote Builds could not reach the broker or the selected registered host before Run. The refusal detail identifies the hosted connection failure. Remote Builds does not try SSH. This is a before-start refusal, so it is safe to retry.

**`runner_authentication_failed`.** Authentication to the broker or runner failed. Run `ck account login` when the detail is `hosted_account_auth_required`.

**"one file on this disk: Foo.rs and foo.rs".** Your project has two files whose names differ only in upper and lower case, and your disk has room for only one of them. The build gets both as they are committed. If you changed the one on your disk, it gets your change under the name the file has there. A Windows build refuses such a project.

**"the job ended with exit code …, but its output isn't kept any more".** The server deletes a job's output after 24 hours. The exit code is what the job really ended with. `ck motor attach` itself ends with 201 then.

**`git` fails inside a Windows job with "not a git repository".** Windows checkouts have no `.git` folder. Run Git commands on Linux or on your computer, and use `CK_REMOTE_SOURCE_COMMIT` if the build needs the commit.

**`git log` shows a single commit "Files of commit …, whose full history isn't in the clone".** Your clone has only part of its history, for example because it was made with `git clone --depth 1`. The build has all your files, but not the history. If it needs the history or the real commit ID, run `git fetch --unshallow` on your computer first.

**A Linux job is reported as killed at its memory limit.** The job used more memory than it was given. Ask for more with `--memory`.

### Refusal reasons

A job refused before start never ran. The most common reasons:

| Reason | What it means |
| --- | --- |
| `queue_wait_exceeded` | The job's queue-wait budget ran out while it waited for a free machine, at the broker or in a machine's queue. |
| `runner_full` | No machine could take the job, or the Windows runner's VM slot was busy. |
| `unreachable` | Remote Builds couldn't reach the server or runner. |
| `snapshot_failed` | The snapshot couldn't be captured, or untracked files are over 2 GiB. |
| `workspace_key_rejected` | The checkout, working folder or a sibling path isn't allowed. |
| `network_unsupported` | The job needs internet access, by request or by default, and can't get it. |
| `platform_unsupported` | The broker cannot place the requested platform for your account, or the selected runner does not serve it. |
| `request_rejected` | The request isn't allowed, for example a memory size no server can hold or a direct run without an allowed timeout. |
| `store_damaged` | The build history is damaged. Keep the file and run `ck doctor`. No build was started. |
| `store_newer` | A newer version of Remote Builds wrote the build history. Update Remote Builds. No build was started. |
| `runner_authentication_failed` | Your sign-in or the permission for the server wasn't accepted, or the vault that keeps your sign-in is locked. |
| `transfer_interrupted` | The upload was cut off or stalled. |
| `runner_disk_full` | The runner is low on disk space. |
| `runner_draining` | The runner is shutting down for maintenance. |
