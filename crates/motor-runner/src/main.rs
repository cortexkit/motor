use motor_runner::{serve, Config, Runner};
use std::{io, path::PathBuf};
#[cfg(unix)]
use std::{
    io::{Read, Write},
    time::Instant,
};

const DRAIN_TRANSPORT_MARGIN_S: u64 = 20;
const MAX_DRAIN_TIMEOUT_S: u64 = 86_400;

#[cfg(windows)]
mod native_service;
#[cfg(any(windows, test))]
mod service_logging;

fn init_stderr_logging() -> Result<(), tracing::dispatcher::SetGlobalDefaultError> {
    motor_protocol::logging::init_stderr(LOG_PREFIX)
}

fn main() -> io::Result<()> {
    #[cfg(not(windows))]
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    // A Boat job unit execs the runner as its PID namespace init. It must fork
    // while the process is still single-threaded, before any runtime or logging
    // starts, and its arguments carry the job command as raw bytes.
    #[cfg(target_os = "linux")]
    {
        let mut raw = std::env::args_os().skip(1);
        if raw
            .next()
            .is_some_and(|mode| mode == motor_runner::JOB_PID_INIT_MODE)
        {
            motor_runner::job_pid_init(raw.collect());
        }
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(target_os = "linux")]
    if let Some(result) = motor_runner::dispatch_permission_helper(&args) {
        return result;
    }
    #[cfg(windows)]
    if args.first().is_some_and(|arg| arg == "service") {
        return native_service::dispatch();
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(args))
}

async fn run(args: Vec<String>) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if let Some(result) = motor_runner::dispatch_permission_helper(&args) {
        return result;
    }
    if version_requested(&args) {
        println!("{}", binary_version());
        return Ok(());
    }
    #[cfg(windows)]
    if args == ["probe-peers"] {
        return motor_runner::hyperv_probe_peers();
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|arg| arg == "check-tenant-cargo-fetch")
    {
        if args.len() != 3 || args[1] != "--scratch" {
            return Err(io::Error::other(
                "check-tenant-cargo-fetch requires --scratch DIR",
            ));
        }
        motor_runner::check_tenant_cargo_fetch(std::path::Path::new(&args[2]))?;
        println!(
            "PASS runner trusted cargo prefetch: itoa 1.0.18 fetched online into a cold cache"
        );
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|arg| arg == "check-javascript-setup")
    {
        return check_javascript_setup(&args[1..]);
    }
    #[cfg(target_os = "linux")]
    if args.first().is_some_and(|arg| arg == "tenant-agent") {
        if args.len() != 1 {
            return Err(io::Error::other("tenant-agent takes no arguments"));
        }
        let _ = init_stderr_logging();
        return motor_runner::serve_agent().await;
    }
    #[cfg(target_os = "linux")]
    if args.first().is_some_and(|arg| arg == "print-job-hello") {
        return print_job_hello(&args[1..], io::stdout().lock());
    }
    #[cfg(unix)]
    if args.first().is_some_and(|arg| arg == "seed-git") {
        println!("{}", motor_runner::seed_git(&args[1..])?);
        return Ok(());
    }
    #[cfg(unix)]
    if args.first().is_some_and(|arg| arg == "windows-prepare") {
        if args.len() != 2 {
            return Err(io::Error::other("windows-prepare requires a plan file"));
        }
        return motor_runner::windows_prepare(std::path::Path::new(&args[1]));
    }
    let mut args = args.into_iter();
    let operation = args.next().unwrap_or_else(|| "serve".into());
    let mut config = default_config()?;
    if operation == "forget-caller-root" {
        return forget_caller_root_args(args.collect());
    }
    let (job, drain_timeout_s, exit_after) = configure_options(&mut config, args)?;
    if operation == "print-hello" {
        serde_json::to_writer(
            std::io::stdout(),
            &motor_runner::runner_hello(&config, true, true, true),
        )?;
        println!();
        return Ok(());
    }
    match operation.as_str() {
        "metrics-key" => {
            println!("{}", motor_runner::metrics::public_key(&config)?);
            Ok(())
        }
        "metrics-push" => {
            let _ = init_stderr_logging();
            tokio::task::spawn_blocking(move || motor_runner::metrics::run(&config))
                .await.map_err(io::Error::other)?
        }
        "check-options" => Ok(()),
        "qualification-gate-version" => {
            println!("qualification-gate-v1");
            Ok(())
        }
        #[cfg(windows)]
        "windows-no-ssh-version" => {
            println!("windows-no-ssh-v1");
            Ok(())
        }
        #[cfg(windows)]
        "qualify-prep" => motor_runner::hyperv_qualify_prep(config),
        #[cfg(windows)]
        "qualify-prep-offline-cargo" => motor_runner::hyperv_qualify_prep_offline_cargo(config),
        #[cfg(windows)]
        "qualify-prep-local-registry" => motor_runner::hyperv_qualify_prep_local_registry(config),
        #[cfg(windows)]
        "qualify-disconnect" => motor_runner::hyperv_qualify_disconnect(config),
        "drain" | "resume" => {
            use motor_protocol::*;
            let resume = operation == "resume";
            return tokio::time::timeout(
                if resume {
                    std::time::Duration::from_secs(20)
                } else {
                    drain_transport_timeout(drain_timeout_s)
                },
                async {
                    let mut socket = motor_runner::local_transport::connect(&config.socket_path()).await?;
                    write_frame_async(
                        &mut socket,
                        &Frame::Hello { return_paths: false, return_chunked_max_bytes: None, job_vm_memory_mib: None, return_chunked: false, queue_move: false, sibling_paths: false, dependency_deltas: false, protocol_version: PROTOCOL_VERSION, started: true, default_branch_tip: false, gate_jobs: false, platforms: Vec::new() },
                    )
                    .await?;
                    loop {
                        match read_frame_async(&mut socket).await? {
                            Some(Frame::Hello {
                                protocol_version: PROTOCOL_VERSION,
                                ..
                            }) => break,
                            Some(Frame::Heartbeat { .. }) => {}
                            _ => {
                                return Err(io::Error::other(
                                    if resume { "runner did not negotiate resume protocol" } else { "runner did not negotiate drain protocol" },
                                ))
                            }
                        }
                    }
                    write_frame_async(
                        &mut socket,
                        &if resume { Frame::Resume } else { Frame::Drain {
                            deadline_s: drain_timeout_s,
                            exit_after,
                        } },
                    )
                    .await?;
                    loop {
                        match read_frame_async(&mut socket).await? {
                    Some(Frame::ResumeReply { resumed: true }) if resume => {
                        println!("runner admission resumed");
                        return Ok(());
                    }
                    Some(Frame::ResumeReply { resumed: false }) if resume => {
                        return Err(io::Error::other("runner refused to resume admission"));
                    }
                    Some(Frame::DrainReply { timed_out: false, restart_recoverable_jobs }) if !resume => {
                        if let Some(jobs) = restart_recoverable_jobs {
                            println!("runner drain ended without a deadline timeout; leaving {jobs} restart-recoverable jobs to reattach");
                        } else {
                            println!("runner drain ended without a deadline timeout (older daemon did not report restart-recoverable jobs)");
                        }
                        return Ok(());
                    }
                    Some(Frame::DrainReply { timed_out: true, .. }) if !resume => {
                        return Err(io::Error::other(
                            "drain deadline exceeded; surviving jobs will be recovered on restart",
                        ))
                    }
                    None => {
                        if resume {
                            return Err(io::Error::other("runner closed before acknowledging resume (older daemons may not support Resume)"));
                        }
                        return Err(io::Error::other("runner closed before acknowledging drain"))
                    }
                    _ => {}
                }
                    }
                },
            )
            .await
            .map_err(|_| io::Error::other("drain transport deadline exceeded"))?;
        }
        #[cfg(unix)]
        "connect" | "forward" => tokio::task::spawn_blocking(move || -> io::Result<()> {
            let _ = init_stderr_logging();
            let started = Instant::now();
            tracing::info!(?job, instance = %config.instance, "runner bridge starting");
            let mut read = std::os::unix::net::UnixStream::connect(config.socket_path())?;
            tracing::info!(
                ?job,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "runner bridge socket connected"
            );
            let mut write = read.try_clone()?;
            std::thread::spawn(move || {
                let _ = io::copy(&mut io::stdin().lock(), &mut write);
                let _ = write.shutdown(std::net::Shutdown::Write);
            });
            match forward_output(&mut read, &mut io::stdout().lock(), started) {
                // Closing an SSH channel is normal, not a runner failure.
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                result => result,
            }
        })
        .await
        .map_err(io::Error::other)?,
        #[cfg(windows)]
        "connect" | "forward" => {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let pipe = motor_runner::local_transport::connect(&config.socket_path()).await?;
            let (mut read, mut write) = tokio::io::split(pipe);
            let mut input = tokio::io::stdin();
            let mut output = tokio::io::stdout();
            let _ = job;
            let result = tokio::select! {
                result = tokio::io::copy(&mut input, &mut write) => result,
                result = async {
                    let mut buffer = [0; 16 * 1024];
                    let mut total = 0;
                    loop {
                        let count = read.read(&mut buffer).await?;
                        if count == 0 { return Ok::<u64, io::Error>(total); }
                        output.write_all(&buffer[..count]).await?;
                        output.flush().await?;
                        total += count as u64;
                    }
                } => result,
            };
            // Stdin uses a blocking OS read. Exiting also cancels that read when
            // sshd closes the channel, rather than retaining a bridge process.
            if let Err(error) = result { if error.kind() != io::ErrorKind::BrokenPipe { return Err(error); } }
            std::process::exit(0)
        }
        "serve" => {
            // Without a subscriber every tracing event the runner reports (dispatch
            // and persistence failures among them) is silently discarded. Route
            // them to stderr, adding a timestamp only if stderr is not the journal.
            #[cfg(unix)]
            if let Err(error) = init_stderr_logging() {
                eprintln!("{LOG_PREFIX} logging unavailable: {error}");
            }
            #[cfg(windows)]
            {
                service_logging::init(&config.state_root.join(&config.instance))?;
            }
            // A tenant runner is root inside its own VM; its privileged helpers
            // run directly, starting with the ones Runner::open itself needs.
            #[cfg(target_os = "linux")]
            if config.tenant_vm {
                motor_runner::run_helpers_directly_as_root()?;
            }
            motor_runner::metrics::start(&config)?;
            let runner = Runner::open(config)?;
            #[cfg(windows)]
            native_service::watch_power_and_stop(runner.clone())?;
            #[cfg(unix)]
            {
                let mut signal =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())?;
                let r = runner.clone();
                tokio::spawn(async move {
                    if signal.recv().await.is_some() {
                        tokio::task::spawn_blocking(move || {
                            r.begin_drain(
                                std::time::Duration::from_secs(drain_timeout_s.min(86400)),
                                true,
                            )
                        })
                        .await
                        .ok();
                    }
                });
            }
            let socket = runner.config().socket_path();
            #[cfg(unix)]
            let listener = {
            if socket.exists() {
                std::fs::remove_file(&socket)?;
            }
            let listener = tokio::net::UnixListener::bind(&socket)?;
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
            listener
            };
            #[cfg(windows)]
            let listener = motor_runner::local_transport::Listener::bind(&socket)?;
            tracing::info!(
                instance = %runner.config().instance,
                socket = %socket.display(),
                version = binary_version(),
                "motor-runner serving"
            );
            #[cfg(target_os = "linux")]
            if runner.config().tenant_vm {
                if let Some(directory) = &runner.config().tenant_socket_dir {
                    let tenant = motor_runner::serve_tenant_local(runner.clone(), directory);
                    tokio::select! { result = serve(runner.clone(), listener) => result?, result = tenant => result? }
                } else {
                    let tenant = motor_runner::serve_tenant(runner.clone());
                    tokio::select! { result = serve(runner, listener) => result?, result = tenant => result? }
                }
            } else {
                serve(runner, listener).await?;
            }
            #[cfg(windows)]
            {
                let qualification_socket = std::path::PathBuf::from(format!(
                    r"\\.\pipe\motor-runner-{}-qualification", runner.config().instance));
                let qualification = motor_runner::local_transport::Listener::bind_qualification(&qualification_socket)?;
                let direct = async {
                    tokio::try_join!(serve(runner.clone(), listener), serve(runner.clone(), qualification))?;
                    Ok::<(), io::Error>(())
                };
                if runner.config().vm_tenant_channels.is_some() {
                    tokio::try_join!(motor_runner::serve_vm_tenant_local(runner.clone()), direct)?;
                } else {
                    direct.await?;
                }
            }
            #[cfg(target_os = "macos")]
            if runner.config().vm_tenant_channels.is_some() {
                tokio::select! { biased; result = motor_runner::serve_vm_tenant_local(runner.clone()) => result?, result = serve(runner.clone(), listener) => result? }
            } else {
                serve(runner, listener).await?;
            }
            // A bounded drain must not wait indefinitely for a filesystem task
            // on Tokio's blocking pool while the runtime is being destroyed.
            #[cfg(unix)]
            std::process::exit(0);
            #[cfg(windows)]
            Ok(())
        }
        _ => Err(io::Error::other(
              "usage: motor-runner serve|connect|drain|resume|metrics-key|metrics-push|tenant-agent|forget-caller-root --prefix PREFIX [--instance NAME] [--drain-timeout-s SECONDS] [--backend host|vm|windows-vm|macos-vm] [--tenant-vm] [--vm-config FILE] [--development-allow-host-backend] [--remote-cache true|false] [--metrics-push --metrics-endpoint HTTPS_ORIGIN --metrics-host-id ID]",
        )),
    }
}

/// `forget-caller-root --prefix P <serve options>`: retire one mapping with
/// the runner stopped. Serve options are parsed exactly as `check-options`
/// parses them, so instance, state root, boat profile and owned roots match
/// the serve process. A `--caller-root` entry for the forgotten prefix must
/// use the recorded host root; entries for other prefixes are parsed and
/// ignored.
fn forget_caller_root_args(args: Vec<String>) -> io::Result<()> {
    let mut prefix = None;
    let mut serve = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--prefix" {
            prefix =
                Some(args.next().ok_or_else(|| {
                    io::Error::other("forget-caller-root requires --prefix PREFIX")
                })?);
        } else {
            serve.push(arg);
        }
    }
    let prefix =
        prefix.ok_or_else(|| io::Error::other("forget-caller-root requires --prefix PREFIX"))?;
    let home = PathBuf::from(
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .ok_or_else(|| io::Error::other("HOME/USERPROFILE is unset"))?,
    );
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let mut config = Config::new(data.join("cortexkit/motor-runner"), "main");
    config.isolate_jobs = cfg!(target_os = "linux");
    config.build_slot_root = data.join("cortexkit/motor-build-slots");
    let _ = configure_options(&mut config, serve.into_iter())?;
    #[cfg(target_os = "linux")]
    return motor_runner::forget_caller_root(&config, &prefix).map(|_| ());
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (config, prefix);
        Err(io::Error::other(
            "forget-caller-root is only supported on Linux runners, where caller roots are mapped",
        ))
    }
}

/// `check-javascript-setup --scratch DIR [--tenant-vm] [--boat-profile]`:
/// the role flags are the ones `serve` takes, so the check looks for the
/// JavaScript tools exactly where that serving runner will.
#[cfg(target_os = "linux")]
fn check_javascript_setup(args: &[String]) -> io::Result<()> {
    let mut config = Config::new("/nonexistent", "javascript-setup-check");
    let mut scratch = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--tenant-vm" => config.tenant_vm = true,
            "--boat-profile" => config.boat_profile = true,
            "--scratch" => {
                scratch =
                    Some(PathBuf::from(args.next().ok_or_else(|| {
                        io::Error::other("--scratch needs a directory")
                    })?))
            }
            _ => return Err(io::Error::other(format!("unknown option {arg}"))),
        }
    }
    let scratch =
        scratch.ok_or_else(|| io::Error::other("check-javascript-setup requires --scratch DIR"))?;
    println!(
        "{}",
        motor_runner::check_javascript_setup(&config, &scratch)?
    );
    println!(
        "PASS runner JavaScript setup: bun.lock, package-lock.json and pnpm-lock.yaml installs"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn print_job_hello(args: &[String], mut output: impl Write) -> io::Result<()> {
    use motor_protocol::job_runner_profile as profile;

    if !matches!(args, [name] if name == profile::NAME) {
        return Err(io::Error::other(format!(
            "usage: motor-runner print-job-hello {}",
            profile::NAME
        )));
    }
    // The profile pins only capability options; account, disk and CPU settings
    // come from the helper at boot and are not needed to answer Hello.
    let mut config = Config::new("/nonexistent", "job-hello");
    config.isolate_jobs = true;
    let options = [
        profile::BOOT_ROLE_ARGS,
        profile::BOOT_RETURN_ARGS,
        profile::GUEST_FLAG,
    ];
    configure_options(
        &mut config,
        options
            .into_iter()
            .flat_map(str::split_ascii_whitespace)
            .map(str::to_owned),
    )?;
    serde_json::to_writer(
        &mut output,
        &motor_runner::runner_hello(&config, true, true, true),
    )?;
    writeln!(output)
}

fn default_config() -> io::Result<Config> {
    let home = PathBuf::from(
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .ok_or_else(|| io::Error::other("HOME/USERPROFILE is unset"))?,
    );
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let mut config = Config::new(data.join("cortexkit/motor-runner"), "main");
    // Never silently fall back to the runner's administrative account on Linux.
    config.isolate_jobs = cfg!(target_os = "linux");
    config.build_slot_root = data.join("cortexkit/motor-build-slots");
    Ok(config)
}

fn configure_options(
    config: &mut Config,
    mut args: impl Iterator<Item = String>,
) -> io::Result<(Option<motor_protocol::Uuid>, u64, bool)> {
    let mut job = None;
    let mut drain_timeout_s = 1800;
    let mut exit_after = true;
    while let Some(arg) = args.next() {
        if arg == "--metrics-push" {
            config.metrics.enabled = true;
            continue;
        }
        if arg == "--tenant-vm" {
            config.tenant_vm = true;
            continue;
        }
        if arg == "--per-job" {
            config.per_job = true;
            continue;
        }
        if arg == "--boat-profile" {
            config.boat_profile = true;
            config.disk_reserve_bytes = motor_runner::BOAT_DISK_RESERVE_BYTES;
            continue;
        }
        if arg == "--development-allow-host-backend" {
            config.development_allow_host_backend = true;
            continue;
        }
        let value = args
            .next()
            .ok_or_else(|| io::Error::other("missing option value"))?;
        match arg.as_str() {
            "--metrics-endpoint" => config.metrics.endpoint = Some(value),
            "--metrics-host-id" => config.metrics.host_id = Some(value),
            "--metrics-key-file" => config.metrics.key_file = Some(value.into()),
            "--metrics-counter-journal" => config.metrics.counter_journal = Some(value.into()),
            "--instance" => config.instance = value,
            "--account-subject" => config.account_subject = Some(value),
            "--fixed-path-repository" => config.fixed_path_repositories.push(value),
            "--remote-cache" => config.remote_cache = value.parse().map_err(io::Error::other)?,
            "--remote-cache-max-job-put-objects" => {
                config.remote_cache_max_job_put_objects =
                    value.parse().map_err(io::Error::other)?;
            }
            "--remote-cache-max-job-put-bytes" => {
                config.remote_cache_max_job_put_bytes = value.parse().map_err(io::Error::other)?;
            }
            "--remote-cache-max-job-puts" => {
                config.remote_cache_max_job_puts = value.parse().map_err(io::Error::other)?;
            }
            "--remote-cache-forwarder-port" => {
                let (tool, port) = value
                    .split_once(':')
                    .ok_or_else(|| io::Error::other("expected tool:port"))?;
                if !matches!(tool, "sccache" | "ccache") {
                    return Err(io::Error::other("unknown cache tool"));
                }
                config
                    .remote_cache_forwarder_ports
                    .insert(tool.into(), port.parse().map_err(io::Error::other)?);
            }
            "--state-root" => config.state_root = value.into(),
            "--caller-root" => config
                .caller_roots
                .push(motor_runner::CallerRoot::parse(&value)?),
            "--tenant-socket-dir" => config.tenant_socket_dir = Some(value.into()),
            "--vm-tenant-channels" => config.vm_tenant_channels = Some(value.into()),
            "--vm-tenant-host" => config.vm_tenant_host = Some(value),
            "--build-slot-root" => config.build_slot_root = value.into(),
            "--max-weight" => config.max_weight = value.parse().map_err(io::Error::other)?,
            "--reserve-daemon-core" => {
                config.reserve_daemon_core = value.parse().map_err(io::Error::other)?
            }
            "--boat-memory-max-bytes" => {
                config.boat_memory_max_bytes = Some(value.parse().map_err(io::Error::other)?)
            }
            "--max-queue-depth" => {
                config.max_queue_depth = value.parse().map_err(io::Error::other)?
            }
            "--return-chunked-max-bytes" => {
                config.return_chunked_max_bytes = Some(value.parse().map_err(io::Error::other)?)
            }
            "--return-budget-bytes" => {
                config.return_budget_bytes = Some(value.parse().map_err(io::Error::other)?)
            }
            "--rustc-slots" => config.rustc_slots = value.parse().map_err(io::Error::other)?,
            "--sccache-size-gib" => {
                config.sccache_size_gib = value.parse().map_err(io::Error::other)?
            }
            "--free-space-floor-bytes" => {
                config.free_space_floor_bytes = value.parse().map_err(io::Error::other)?
            }
            "--free-space-eviction-bytes" => {
                config.free_space_eviction_bytes = Some(value.parse().map_err(io::Error::other)?)
            }
            "--build-folder-cap-bytes" => {
                config.build_folder_cap_bytes = value.parse().map_err(io::Error::other)?
            }
            "--workspace-root" => config.workspace_roots.push(value.into()),
            "--snapshot-prefetch-timeout-s" => {
                config.snapshot_prefetch_timeout =
                    std::time::Duration::from_secs(value.parse().map_err(io::Error::other)?)
            }
            "--snapshot-javascript-timeout-s" => {
                config.snapshot_javascript_timeout =
                    std::time::Duration::from_secs(value.parse().map_err(io::Error::other)?)
            }
            "--writer-runtime-limit-secs" => {
                config.writer_runtime_limit =
                    std::time::Duration::from_secs(value.parse().map_err(io::Error::other)?)
            }
            "--sibling-freshness-entries" => {
                config.sibling_freshness_entries = value.parse().map_err(io::Error::other)?
            }
            "--sibling-snapshot-cap" => {
                config.sibling_snapshot_cap = value.parse().map_err(io::Error::other)?
            }
            "--sibling-snapshot-idle-s" => {
                config.sibling_snapshot_idle =
                    std::time::Duration::from_secs(value.parse().map_err(io::Error::other)?)
            }
            "--owned-workspace-root" => config.owned_workspace_roots.push(value.into()),
            "--backend" => config.backend = value.parse()?,
            "--job-network" => config.job_network = Some(value.parse()?),
            "--vm-config" => config.vm_config = Some(value.into()),
            "--windows-cpus" => config.windows_cpus = Some(value),
            "--windows-slot-lock" => config.windows_slot_lock = Some(value.into()),
            "--linux-cpus" => config.linux_cpus = Some(value),
            "--job" => job = value.parse::<motor_protocol::Uuid>().ok(),
            "--drain-timeout-s" => {
                drain_timeout_s = value.parse::<u64>().map_err(io::Error::other)?
            }
            "--exit-after-drain" => exit_after = value.parse::<bool>().map_err(io::Error::other)?,
            _ => return Err(io::Error::other(format!("unknown option {arg}"))),
        }
    }
    if config.tenant_socket_dir.is_some() && !config.tenant_vm {
        return Err(io::Error::other("--tenant-socket-dir requires --tenant-vm"));
    }
    if config.tenant_vm
        && (!cfg!(target_os = "linux") || config.backend != motor_runner::BackendKind::Host)
    {
        return Err(io::Error::other(
            "--tenant-vm requires the Linux host backend",
        ));
    }
    if config.boat_profile
        && (!cfg!(target_os = "linux")
            || config.backend != motor_runner::BackendKind::Host
            || (config.tenant_vm && config.tenant_socket_dir.is_none()))
    {
        return Err(io::Error::other(
            "--boat-profile requires the Linux host backend; tenant mode must use root-private local sockets",
        ));
    }
    config.check_options()?;
    config.metrics.check()?;
    Ok((job, drain_timeout_s, exit_after))
}

#[cfg(test)]
mod vm_tenant_options {
    use super::*;

    #[test]
    fn vm_tenant_flags_are_paired_and_exclude_tenant_vm() {
        for args in [
            vec!["--vm-tenant-channels", "/channels"],
            vec!["--vm-tenant-host", "123"],
            vec![
                "--tenant-vm",
                "--vm-tenant-channels",
                "/channels",
                "--vm-tenant-host",
                "123",
            ],
        ] {
            let mut config = Config::new("/state", "test");
            let error =
                configure_options(&mut config, args.into_iter().map(str::to_owned)).unwrap_err();
            if cfg!(target_os = "linux") || !config.tenant_vm {
                assert!(
                    error.to_string().contains("must be set together"),
                    "{error}"
                );
            } else {
                assert!(
                    error.to_string().contains("--tenant-vm requires"),
                    "{error}"
                );
            }
        }
    }
}

#[cfg(all(test, windows))]
#[path = "tenant_local/windows_tests.rs"]
mod vm_tenant_windows_tests;

#[cfg(test)]
mod fixed_path_options {
    use super::*;

    const SUBJECT: &str = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV";

    #[test]
    #[cfg(target_os = "linux")]
    fn per_job_option_requires_tenant_mode_and_keeps_isolation() {
        assert!(parse(&["--per-job"], true).is_err());
        assert!(parse(&["--per-job", "--tenant-vm", "--boat-profile"], true).is_err());
        let config = parse(&["--per-job", "--tenant-vm"], true).unwrap();
        assert!(config.per_job);
        assert!(config.isolate_jobs);
        assert!(!config.boat_profile);
    }

    fn parse(args: &[&str], isolate_jobs: bool) -> io::Result<Config> {
        let mut config = Config::new("/state", "test");
        config.isolate_jobs = isolate_jobs;
        configure_options(&mut config, args.iter().map(|s| (*s).to_owned()))?;
        Ok(config)
    }

    #[test]
    fn accepts_fixed_path_roots_and_wildcard_without_tenant_mode() {
        for subject in [SUBJECT, "org:01ARZ3NDEKTSV4RRFFQ69G5FAV"] {
            let config = parse(
                &[
                    "--fixed-path-repository",
                    "/repo/a",
                    "--account-subject",
                    subject,
                    "--fixed-path-repository",
                    "/repo/b",
                ],
                true,
            )
            .unwrap();
            assert_eq!(config.fixed_path_repositories, ["/repo/a", "/repo/b"]);
            assert_eq!(config.account_subject.as_deref(), Some(subject));
            assert!(!config.tenant_vm);
        }
        assert_eq!(
            parse(
                &["--account-subject", SUBJECT, "--fixed-path-repository", "*"],
                true
            )
            .unwrap()
            .fixed_path_repositories,
            ["*"]
        );
    }

    #[test]
    fn refuses_malformed_fixed_path_roots() {
        for roots in [
            vec!["relative"],
            vec![""],
            vec!["/repo a"],
            vec!["/repo\ta"],
            vec!["/repo\u{2003}a"],
            vec!["/repo", "/repo"],
            vec!["*", "/repo"],
            vec!["/repo", "*"],
            vec!["*", "*"],
        ] {
            let mut args = vec!["--account-subject", SUBJECT];
            for root in &roots {
                args.extend(["--fixed-path-repository", root]);
            }
            let err = parse(&args, true).err().expect("invalid roots accepted");
            assert!(
                err.to_string().contains("distinct absolute roots"),
                "{roots:?}: {err}"
            );
        }
        assert!(parse(&["--fixed-path-repository"], true).is_err());
        assert!(parse(&["--account-subject"], true).is_err());
    }

    #[test]
    fn fixed_paths_require_subject_and_isolation_only_when_enabled() {
        let err = parse(&["--fixed-path-repository", "/repo"], true)
            .err()
            .unwrap();
        assert!(err.to_string().contains("requires --account-subject"));
        for subject in [
            "",
            "user:01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "acct:short",
            "acct:01arz3ndektsv4rrffq69g5fav",
            "acct:01ARZ3NDEKTSV4RRFFQ69G5FAI",
            "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV0",
        ] {
            let err = parse(
                &[
                    "--fixed-path-repository",
                    "/repo",
                    "--account-subject",
                    subject,
                ],
                true,
            )
            .err()
            .expect("invalid subject accepted");
            assert!(
                err.to_string().contains("requires --account-subject"),
                "{subject}: {err}"
            );
        }
        let err = parse(
            &[
                "--fixed-path-repository",
                "/repo",
                "--account-subject",
                SUBJECT,
            ],
            false,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("requires job isolation"));
        // A Boat image serves every account, so there each job's lease names
        // the one in its path. No other runner may leave the account out.
        #[cfg(target_os = "linux")]
        {
            let boat = [
                "--boat-profile",
                "--tenant-vm",
                "--tenant-socket-dir",
                "/run/motor-tenant",
                "--fixed-path-repository",
                "*",
            ];
            assert!(parse(&boat, true).unwrap().account_subject.is_none());
            assert!(parse(&boat, false).is_err());
            let malformed = [&boat[..], &["--account-subject", "acct:short"]].concat();
            assert!(parse(&malformed, true).is_err());
            for role in [&["--tenant-vm"][..], &["--tenant-vm", "--per-job"]] {
                let args = [role, &["--fixed-path-repository", "*"]].concat();
                let err = parse(&args, true).err().unwrap();
                assert!(err.to_string().contains("requires --account-subject"));
            }
        }
        let config = parse(&[], false).unwrap();
        assert!(config.fixed_path_repositories.is_empty());
        assert!(config.account_subject.is_none());
        assert!(parse(&["--account-subject", "not-a-subject"], false).is_ok());
    }
}

#[cfg(test)]
mod tenant_options {
    use super::*;

    #[test]
    fn tenant_flag_takes_no_value_and_requires_linux_host_backend() {
        let mut config = Config::new("unused", "test");
        let result = configure_options(
            &mut config,
            ["--tenant-vm", "--max-weight", "2"]
                .into_iter()
                .map(str::to_owned),
        );
        assert_eq!(result.is_ok(), cfg!(target_os = "linux"));
        assert!(config.tenant_vm);
        assert_eq!(config.max_weight, 2);
        let mut config = Config::new("unused", "test");
        assert!(configure_options(
            &mut config,
            ["--tenant-vm", "--backend", "vm"]
                .into_iter()
                .map(str::to_owned)
        )
        .is_err());
    }
}

#[test]
fn boat_profile_is_an_explicit_linux_host_option() {
    let mut config = Config::new("/unused", "boat");
    let result = configure_options(&mut config, ["--boat-profile".into()].into_iter());
    assert_eq!(result.is_ok(), cfg!(target_os = "linux"));
    assert!(config.boat_profile);
    let mut config = Config::new("/unused", "boat");
    assert!(configure_options(
        &mut config,
        ["--boat-profile".into(), "--backend".into(), "vm".into()].into_iter()
    )
    .is_err());
    let mut config = Config::new("/unused", "boat");
    let local = configure_options(
        &mut config,
        [
            "--boat-profile".into(),
            "--tenant-vm".into(),
            "--tenant-socket-dir".into(),
            "/run/motor-tenant".into(),
        ]
        .into_iter(),
    );
    assert_eq!(local.is_ok(), cfg!(target_os = "linux"));
}

#[test]
fn daemon_core_reservation_is_disabled_only_by_an_explicit_flag() {
    let mut config = Config::new("/unused", "boat");
    assert!(config.reserve_daemon_core);
    configure_options(
        &mut config,
        ["--reserve-daemon-core".into(), "false".into()].into_iter(),
    )
    .unwrap();
    assert!(!config.reserve_daemon_core);
}

#[test]
fn remote_cache_requires_explicit_opt_in() {
    let mut config = Config::new("/unused", "main");
    assert!(!config.remote_cache);
    configure_options(
        &mut config,
        ["--remote-cache".into(), "true".into()].into_iter(),
    )
    .unwrap();
    assert!(config.remote_cache);
    configure_options(
        &mut config,
        ["--remote-cache".into(), "false".into()].into_iter(),
    )
    .unwrap();
    assert!(!config.remote_cache);
}

#[cfg(test)]
mod remote_cache_write_budget_tests {
    use super::*;

    #[test]
    fn flags_override_each_write_budget_and_allow_zero() {
        let mut config = Config::new("unused-write-budget-state", "main");
        assert_eq!(config.remote_cache_max_job_put_objects, 5_000);
        assert_eq!(
            config.remote_cache_max_job_put_bytes,
            8 * 1024 * 1024 * 1024
        );
        assert_eq!(config.remote_cache_max_job_puts, 16);
        configure_options(
            &mut config,
            [
                "--remote-cache-max-job-put-objects",
                "7",
                "--remote-cache-max-job-put-bytes",
                "8589934593",
                "--remote-cache-max-job-puts",
                "2",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(config.remote_cache_max_job_put_objects, 7);
        assert_eq!(config.remote_cache_max_job_put_bytes, 8_589_934_593);
        assert_eq!(config.remote_cache_max_job_puts, 2);
        configure_options(
            &mut config,
            [
                "--remote-cache-max-job-put-objects",
                "0",
                "--remote-cache-max-job-put-bytes",
                "0",
                "--remote-cache-max-job-puts",
                "0",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(config.remote_cache_max_job_put_objects, 0);
        assert_eq!(config.remote_cache_max_job_put_bytes, 0);
        assert_eq!(config.remote_cache_max_job_puts, 0);
    }

    #[test]
    fn write_budget_flags_require_nonnegative_integer_values() {
        for flag in [
            "--remote-cache-max-job-put-objects",
            "--remote-cache-max-job-put-bytes",
            "--remote-cache-max-job-puts",
        ] {
            for value in ["-1", "no", "18446744073709551616"] {
                let mut config = Config::new("unused-write-budget-state", "main");
                assert!(
                    configure_options(&mut config, [flag, value].into_iter().map(str::to_owned))
                        .is_err(),
                    "{flag} {value}"
                );
            }
            let mut config = Config::new("unused-write-budget-state", "main");
            assert!(configure_options(&mut config, [flag].into_iter().map(str::to_owned)).is_err());
        }
    }
}

fn drain_transport_timeout(deadline_s: u64) -> std::time::Duration {
    std::time::Duration::from_secs(deadline_s.min(MAX_DRAIN_TIMEOUT_S) + DRAIN_TRANSPORT_MARGIN_S)
}

#[cfg(all(test, unix))]
#[path = "tests/drain_cli.rs"]
mod drain_cli_tests;

#[cfg(unix)]
fn forward_output(
    read: &mut impl Read,
    write: &mut impl Write,
    started: Instant,
) -> io::Result<()> {
    // On Linux io::copy specializes UnixStream -> stdout pipe into splice with
    // a near-2-GiB request. A blocked next splice can keep the pipe reader from
    // observing a short frame already copied into it. Hello then waits for more
    // socket data (or EOF), even though the runner answered immediately. Use a
    // bounded userspace read and flush each chunk before waiting for more input.
    let mut buffer = [0; 16 * 1024];
    let mut first = true;
    loop {
        let length = match read.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(length) => length,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        write.write_all(&buffer[..length])?;
        write.flush()?;
        if first {
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                bytes = length,
                "runner bridge first output forwarded"
            );
            first = false;
        }
    }
}

const LOG_PREFIX: &str = "[motor-runner]";

fn version_requested(args: &[String]) -> bool {
    args.len() == 1 && args[0] == "--version"
}

fn binary_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        format!(
            "{} ({})",
            env!("CARGO_PKG_VERSION"),
            option_env!("MOTOR_BUILD_COMMIT").unwrap_or("unknown commit")
        )
    })
}

#[cfg(test)]
mod metrics_cli_tests {
    use super::*;

    #[test]
    fn monitor_cli_is_explicit_and_keeps_option_values_separate() {
        let mut config = Config::new("unused", "monitor");
        configure_options(
            &mut config,
            [
                "--metrics-host-id",
                "monitor-1",
                "--metrics-endpoint",
                "https://runners.cortexkit.io",
            ]
            .map(str::to_owned)
            .into_iter(),
        )
        .unwrap();
        assert!(!config.metrics.enabled);
        assert_eq!(config.metrics.host_id.as_deref(), Some("monitor-1"));
        let result = configure_options(
            &mut config,
            [
                "--metrics-push",
                "--metrics-key-file",
                "signing-key",
                "--metrics-counter-journal",
                "journal",
            ]
            .map(str::to_owned)
            .into_iter(),
        );
        result.unwrap();
        assert!(config.metrics.enabled);
        assert_eq!(config.metrics.key_file, Some(PathBuf::from("signing-key")));
        assert_eq!(
            config.metrics.counter_journal,
            Some(PathBuf::from("journal"))
        );
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn print_job_hello_matches_legacy_job_launch_options() {
        let mut output = Vec::new();
        super::print_job_hello(&["linux-per-job".into()], &mut output).unwrap();
        let pinned: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(pinned["type"], "hello");
        assert_eq!(pinned["return_paths"].as_bool(), Some(true));
        assert_eq!(
            pinned["return_chunked_max_bytes"].as_u64(),
            Some(128 * 1024 * 1024)
        );
        assert!(pinned.get("default_branch_tip").is_none());

        for (vcpu, cache, fixed_paths) in [(1, false, false), (16, true, true)] {
            let mut config = motor_runner::Config::new("/nonexistent", "legacy-job");
            config.isolate_jobs = true;
            let mut options = vec![
                "--backend".into(),
                "host".into(),
                "--tenant-vm".into(),
                "--job-network".into(),
                "veth".into(),
                "--max-weight".into(),
                vcpu.to_string(),
                "--rustc-slots".into(),
                vcpu.to_string(),
                "--return-chunked-max-bytes".into(),
                "134217728".into(),
                "--return-budget-bytes".into(),
                "2147483648".into(),
                "--remote-cache".into(),
                cache.to_string(),
                "--per-job".into(),
            ];
            if fixed_paths {
                options.extend(
                    [
                        "--account-subject",
                        "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV",
                        "--fixed-path-repository",
                        "/repo/fixed",
                    ]
                    .map(str::to_owned),
                );
            }
            super::configure_options(&mut config, options.into_iter()).unwrap();
            let live = serde_json::to_value(motor_runner::runner_hello(&config, true, true, true))
                .unwrap();
            assert_eq!(pinned, live);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn print_job_hello_accepts_only_the_named_profile() {
        let command = "print-job-hello".to_owned();
        assert!(super::run(vec![command.clone(), "linux-per-job".into()])
            .await
            .is_ok());
        for args in [
            vec![command.clone()],
            vec![command.clone(), "tenant".into()],
            vec![command, "linux-per-job".into(), "--remote-cache".into()],
        ] {
            assert!(super::run(args)
                .await
                .unwrap_err()
                .to_string()
                .contains("usage: motor-runner print-job-hello"));
        }
    }

    #[test]
    fn writer_runtime_limit_defaults_to_ninety_minutes_and_rejects_zero() {
        let mut config = motor_runner::Config::new("unused-writer-limit-state", "main");
        assert_eq!(
            config.writer_runtime_limit,
            std::time::Duration::from_secs(5400)
        );
        super::configure_options(
            &mut config,
            ["--writer-runtime-limit-secs".into(), "7200".into()].into_iter(),
        )
        .unwrap();
        assert_eq!(
            config.writer_runtime_limit,
            std::time::Duration::from_secs(7200)
        );
        let error = super::configure_options(
            &mut config,
            ["--writer-runtime-limit-secs".into(), "0".into()].into_iter(),
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("--writer-runtime-limit-secs must be positive"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn print_hello_answers_without_opening_runner_state() {
        let root = cortexkit_test_support::scratch_root()
            .join(format!("print-hello-{}", std::process::id()));
        assert!(!root.exists());
        super::run(vec![
            "print-hello".into(),
            "--state-root".into(),
            root.display().to_string(),
            "--tenant-vm".into(),
        ])
        .await
        .unwrap();
        assert!(!root.exists());
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn helper_operations_reject_malformed_sudo_forms_before_runner_options() {
        for action in [
            "check-staging-links",
            "remove-staging",
            "seal",
            "unseal",
            "physical-chmod",
        ] {
            for args in [
                vec![action.to_owned()],
                vec![format!("{action} x")],
                vec![format!("{action}\tx")],
                vec![action.to_owned(), "x".into(), "--version".into()],
            ] {
                let error = super::run(args).await.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("invalid fixed permissions helper invocation"),
                    "{error}"
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn check_options_accepts_installed_units_with_and_without_caller_roots_without_state() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-check-options");
        // Check both flagged units and flag-off rollback arguments without
        // creating state or starting a daemon.
        let units = [
            (
                include_str!("../../../script/runner/units/motor-runner@e2e.service.d/binary.conf"),
                "/home=/srv/build/callers/e2e/home",
            ),
            (
                include_str!("../../../script/boat-image/motor-boat.service"),
                "/home=/var/lib/motor-boat/state/callers/home",
            ),
        ];
        let mut flagged_unit = None;
        for (unit, caller_root) in units {
            let exec = unit
                .lines()
                .filter_map(|line| line.strip_prefix("ExecStart="))
                .rfind(|line| !line.is_empty())
                .unwrap();
            let flagged: Vec<String> = exec
                .split_whitespace()
                .skip_while(|word| *word != "serve")
                .skip(1)
                // systemd removes the quotes around an argument, as around the
                // Boat unit's '*'.
                .map(|word| word.trim_matches('\'').replace("%i", "e2e"))
                .collect();
            let flags: Vec<usize> = flagged
                .iter()
                .enumerate()
                .filter(|(_, word)| word.starts_with("--caller-root"))
                .map(|(index, _)| index)
                .collect();
            assert_eq!(flags.len(), 1, "{exec}");
            assert_eq!(flagged[flags[0]], "--caller-root", "{exec}");
            assert_eq!(flagged[flags[0] + 1], caller_root, "{exec}");
            let mut unflagged = flagged.clone();
            unflagged.drain(flags[0]..flags[0] + 2);
            flagged_unit.get_or_insert_with(|| flagged.clone());
            for options in [unflagged, flagged] {
                let mut args = vec!["check-options".to_string()];
                args.extend(options);
                args.extend([
                    "--state-root".into(),
                    scratch.join("absent-state").to_str().unwrap().into(),
                ]);
                super::run(args).await.unwrap();
                assert!(!scratch.join("absent-state").exists());
            }
        }
        // A second root for a prefix the unit already maps is refused by name
        // rather than silently overriding the installed mapping.
        let mut args = vec!["check-options".to_string()];
        args.extend(flagged_unit.unwrap());
        args.extend([
            "--state-root".into(),
            scratch.join("absent-state").to_str().unwrap().into(),
            "--caller-root".into(),
            "/home=/srv/build/callers/other/home".into(),
        ]);
        let error = super::run(args).await.unwrap_err().to_string();
        assert!(
            error.contains("caller root /home conflicts with /home"),
            "{error}"
        );
        assert!(!scratch.join("absent-state").exists());
        let args = [
            "check-options",
            "--state-root",
            scratch.join("absent-state").to_str().unwrap(),
            "--caller-root",
            "/home=/callers/home",
            "--caller-root",
            "/home/u=/callers/u",
        ]
        .map(String::from)
        .to_vec();
        let error = super::run(args).await.unwrap_err().to_string();
        assert!(
            error.contains("/home") && error.contains("/home/u"),
            "{error}"
        );
        assert!(!scratch.join("absent-state").exists());
    }

    use super::{configure_options, drain_transport_timeout, Config};
    use motor_runner::BackendKind;

    #[test]
    fn sccache_size_defaults_to_200_gib_and_accepts_a_cap() {
        let mut config = Config::new("unused", "main");
        assert_eq!(config.sccache_size_gib, 200);
        configure_options(
            &mut config,
            ["--sccache-size-gib".into(), "17".into()].into_iter(),
        )
        .unwrap();
        assert_eq!(config.sccache_size_gib, 17);
        assert!(configure_options(
            &mut config,
            ["--sccache-size-gib".into(), "invalid".into()].into_iter()
        )
        .is_err());
        for size in [0, u64::MAX] {
            config.sccache_size_gib = size;
            assert!(motor_runner::Runner::open(config.clone())
                .err()
                .unwrap()
                .to_string()
                .contains("invalid runner configuration"));
        }
    }

    #[test]
    fn backend_options_default_to_host_and_accept_explicit_selection() {
        let mut config = Config::new("unused", "main");
        configure_options(&mut config, [].into_iter()).unwrap();
        assert_eq!(config.backend, BackendKind::Host);
        assert_eq!(config.vm_config, None);
        configure_options(&mut config, ["--backend".into(), "host".into()].into_iter()).unwrap();
        assert_eq!(config.backend, BackendKind::Host);
        for flags in [
            ["--backend", "vm", "--vm-config", "vm.toml"],
            ["--vm-config", "vm.toml", "--backend", "vm"],
        ] {
            let mut config = Config::new("unused", "main");
            configure_options(&mut config, flags.map(String::from).into_iter()).unwrap();
            assert_eq!(config.backend, BackendKind::Vm);
            assert_eq!(config.vm_config, Some("vm.toml".into()));
        }
    }

    #[test]
    fn windows_avoidance_flags_are_opt_in_and_preserve_the_cpu_list() {
        let mut config = Config::new("unused", "main");
        assert!(config.windows_cpus.is_none());
        assert!(config.windows_slot_lock.is_none());
        configure_options(
            &mut config,
            [
                "--windows-cpus",
                "12-15",
                "--windows-slot-lock",
                "/srv/build/motor-windows/slot.lock",
            ]
            .map(String::from)
            .into_iter(),
        )
        .unwrap();
        assert_eq!(config.windows_cpus.as_deref(), Some("12-15"));
        assert_eq!(
            config.windows_slot_lock,
            Some("/srv/build/motor-windows/slot.lock".into())
        );
    }

    #[test]
    fn linux_cpu_list_is_opt_in_and_preserved() {
        let mut config = Config::new("unused", "main");
        assert!(config.linux_cpus.is_none());
        configure_options(
            &mut config,
            ["--linux-cpus", "12-15,28-31", "--max-weight", "16"]
                .map(String::from)
                .into_iter(),
        )
        .unwrap();
        assert_eq!(config.linux_cpus.as_deref(), Some("12-15,28-31"));
        assert_eq!(config.max_weight, 16);
    }

    #[test]
    fn backend_options_defer_config_validation_and_reject_unknown_backend() {
        let mut config = Config::new("unused", "main");
        configure_options(&mut config, ["--backend".into(), "vm".into()].into_iter()).unwrap();
        let error = motor_runner::Runner::open(config.clone())
            .err()
            .expect("VM configuration is required at backend selection");
        assert!(error.to_string().contains("--vm-config"));
        let error = configure_options(&mut config, ["--backend".into(), "typo".into()].into_iter())
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("expected host, vm, windows-vm or macos-vm"));
    }

    #[test]
    fn drain_transport_deadline_includes_the_server_deadline_and_margin() {
        assert_eq!(drain_transport_timeout(2).as_secs(), 22);
        assert_eq!(drain_transport_timeout(1200).as_secs(), 1220);
        assert_eq!(drain_transport_timeout(86_401).as_secs(), 86_420);
    }

    use super::{binary_version, version_requested};

    #[test]
    fn version_argument_is_recognized_without_runner_configuration() {
        assert!(version_requested(&["--version".into()]));
        assert!(!version_requested(&[]));
        assert!(!version_requested(&["--version".into(), "extra".into()]));
        let commit = option_env!("MOTOR_BUILD_COMMIT").unwrap_or("unknown commit");
        assert_eq!(
            binary_version(),
            format!("{} ({commit})", env!("CARGO_PKG_VERSION"))
        );
    }
}

#[cfg(test)]
#[test]
fn job_network_flag_accepts_only_veth() {
    let mut config = Config::new("/unused", "main");
    configure_options(
        &mut config,
        ["--job-network".into(), "veth".into()].into_iter(),
    )
    .unwrap();
    assert_eq!(
        config.job_network,
        Some(motor_runner::network::JobNetwork::Veth)
    );
    assert!(configure_options(
        &mut config,
        ["--job-network".into(), "pasta".into()].into_iter()
    )
    .is_err());
}

#[test]
fn build_folder_cap_option_defaults_and_parses_bytes() {
    let mut config = Config::new("unused", "test");
    assert_eq!(config.build_folder_cap_bytes, 64 << 30);
    configure_options(
        &mut config,
        ["--build-folder-cap-bytes", "12345"]
            .map(String::from)
            .into_iter(),
    )
    .unwrap();
    assert_eq!(config.build_folder_cap_bytes, 12345);
    assert!(configure_options(
        &mut config,
        ["--build-folder-cap-bytes", "invalid"]
            .map(String::from)
            .into_iter()
    )
    .is_err());
}
