use anyhow::{bail, ensure, Context, Result};
use motor_host::config::{HostMode, HostSettings, LocalRunnerSettings};
use motor_host::enroll;
use motor_host::helper::Control;
#[cfg(unix)]
use motor_host::helper::Helper;
use motor_host::local_runner::LocalRunner;
#[cfg(unix)]
use motor_host::server::admin_socket;
use motor_host::server::{serve_with_slot, unix_ms, Runtime};
use motor_host::state::{Host, Snapshot};
use motor_host::store::SqliteJournal;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[cfg(windows)]
mod native_service;
#[cfg(any(windows, target_os = "macos", test))]
mod service_logging;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    mode: HostMode,
    per_job: Option<motor_host::config::PerJobSettings>,
    local_runner: Option<LocalRunnerSettings>,
    host_id: String,
    listen: String,
    certificate: PathBuf,
    private_key: PathBuf,
    host_signing_key: PathBuf,
    journal_dir: PathBuf,
    #[serde(default, deserialize_with = "present")]
    helper_socket: Option<PathBuf>,
    /// Configurations written for VMs shared by an account still name these
    /// two. Nothing reads them.
    #[serde(default, deserialize_with = "present")]
    registry_dir: Option<serde::de::IgnoredAny>,
    #[serde(default, deserialize_with = "present")]
    bindings: Option<serde::de::IgnoredAny>,
    #[serde(default, deserialize_with = "present")]
    resolvers: Option<Vec<std::net::Ipv4Addr>>,
    #[cfg(unix)]
    admin_socket: PathBuf,
    storage: PathBuf,
    #[serde(default)]
    fake_broker_url: Option<String>,
}

// Optional across modes, but a field present in JSON must still have its
// original type (including rejecting an explicit null).
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

impl Config {
    #[cfg(unix)]
    fn helper(&self) -> Result<Helper> {
        Ok(Helper {
            socket: self
                .helper_socket
                .clone()
                .context("missing field `helper_socket`")?,
            storage: self.storage.clone(),
            capacity: motor_host::capacity::CONFIG.into(),
        })
    }

    fn checked_settings(&self, control: &dyn Control) -> Result<HostSettings> {
        #[cfg(windows)]
        {
            ensure!(
                self.fake_broker_url.is_none(),
                "fake_broker_url is not supported on Windows"
            );
            ensure!(
                self.per_job.is_none(),
                "per_job settings are not supported on Windows"
            );
        }
        if self.mode == HostMode::LocalRunner {
            ensure!(
                self.helper_socket.is_none(),
                "helper_socket is not allowed in local_runner mode"
            );
            ensure!(
                self.registry_dir.is_none(),
                "registry_dir is not allowed in local_runner mode"
            );
            ensure!(
                self.bindings.is_none(),
                "bindings is not allowed in local_runner mode"
            );
            ensure!(
                self.resolvers.is_none(),
                "resolvers is not allowed in local_runner mode"
            );
        } else {
            ensure!(
                self.local_runner.is_none(),
                "local_runner settings require local_runner mode"
            );
            self.helper_socket
                .as_ref()
                .context("missing field `helper_socket`")?;
            self.resolvers
                .as_ref()
                .context("missing field `resolvers`")?;
        }
        HostSettings::from_config(
            self.mode,
            self.per_job.clone(),
            self.local_runner.clone(),
            control,
        )
    }

    fn local_settings(&self) -> Result<(HostSettings, LocalRunner)> {
        let settings = self
            .local_runner
            .as_ref()
            .context("local_runner settings are required")?;
        let runner = LocalRunner::new(settings);
        Ok((self.startup_settings(&runner)?, runner))
    }

    /// Opens the host's state for the server to start with, before anything
    /// acts on it.
    fn open_journal(&self) -> Result<(SqliteJournal, Snapshot)> {
        let (journal, snapshot) = SqliteJournal::open(&self.journal_dir)?;
        snapshot.per_job.check_mode(self.mode)?;
        Ok((journal, snapshot))
    }

    fn startup_settings(&self, control: &dyn Control) -> Result<HostSettings> {
        self.checked_settings(control)
    }
}
fn main() -> Result<()> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    if let Some(version) = version_output(std::env::args_os().skip(1)) {
        println!("{version}");
        return Ok(());
    }
    disable_core_dumps()?;
    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "service")
    {
        return native_service::dispatch();
    }
    #[cfg(target_os = "macos")]
    service_logging::init_stderr()?;
    #[cfg(not(target_os = "macos"))]
    motor_protocol::logging::init_stderr("[motor-host]")?;
    match std::env::args().nth(1).as_deref() {
        Some("keygen") => {
            print!("{}", keygen(std::env::args().skip(2).collect())?.render());
            return Ok(());
        }
        Some("show-enrollment") => {
            print!(
                "{}",
                show_enrollment(std::env::args().skip(2).collect())?.render()
            );
            return Ok(());
        }
        Some("check-config") => {
            let args: Vec<_> = std::env::args_os().skip(2).collect();
            ensure!(
                args.len() == 1,
                "usage: motor-host check-config <config.json>"
            );
            check_config(std::path::Path::new(&args[0]))?;
            println!("host config settings valid");
            return Ok(());
        }
        #[cfg(unix)]
        Some("select-job-images") => {
            let args: Vec<_> = std::env::args_os().skip(2).collect();
            ensure!(
                args.len() == 2,
                "usage: motor-host select-job-images <config.json> <generation>"
            );
            let config: Config = serde_json::from_reader(BufReader::new(File::open(&args[0])?))?;
            ensure!(
                config.mode == HostMode::PerJob,
                "select-job-images requires per_job mode"
            );
            let helper = config.helper()?;
            let settings = config.checked_settings(&helper)?;
            // Opening the journal takes the same exclusive lock as the server.
            let (journal, snapshot) = SqliteJournal::open(&config.journal_dir)?;
            let host = Host::new(settings, snapshot, Box::new(journal));
            let runtime = Runtime::with_image_generations(config.host_id, host, Arc::new(helper));
            let generation = args[1].to_str().context("generation must be UTF-8")?;
            runtime.select_initial_job_images(generation, unix_ms())?;
            println!("initial job image generation selected");
            return Ok(());
        }
        Some("export-journal") => {
            let directory = std::env::args_os()
                .nth(2)
                .context("usage: motor-host export-journal <journal_dir>")?;
            #[cfg(windows)]
            let _protected = {
                let directory = std::path::Path::new(&directory);
                let tree = motor_host::windows_state::Tree::open(
                    directory
                        .parent()
                        .context("journal directory needs a protected parent")?,
                )?;
                tree.validate_journal(directory, true)?;
                tree
            };
            let written = SqliteJournal::export(std::path::Path::new(&directory))?;
            println!("{}", written.display());
            return Ok(());
        }
        _ => {}
    }
    #[cfg(unix)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--sandbox")
    {
        let path = std::env::args_os()
            .nth(2)
            .context("usage: motor-host --sandbox <config.json>")?;
        let config = serde_json::from_reader(BufReader::new(File::open(path)?))?;
        return tokio_runtime()?.block_on(motor_host::sandbox::run(config));
    }
    let path = std::env::args_os()
        .nth(1)
        .context("usage: motor-host <config.json>")?;
    tokio_runtime()?.block_on(run_host(
        path.into(),
        #[cfg(windows)]
        None,
    ))
}

fn tokio_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
}

async fn run_host(
    path: PathBuf,
    #[cfg(windows)] mut service: Option<native_service::Service>,
) -> Result<()> {
    #[cfg(windows)]
    let protected = motor_host::windows_state::Tree::for_config(&path)?;
    let config: Config = serde_json::from_reader(BufReader::new(File::open(&path)?))?;
    #[cfg(windows)]
    if service.is_some() && config.mode == HostMode::LocalRunner {
        service_logging::init(&path, &protected)?;
    }
    #[cfg(windows)]
    validate_windows_keys(&protected, &config, true)?;
    #[cfg(windows)]
    protected.validate_journal(&config.journal_dir, false)?;
    let (settings, control): (_, Arc<dyn Control>) = if config.mode == HostMode::LocalRunner {
        let (settings, runner) = config.local_settings()?;
        (settings, Arc::new(runner))
    } else {
        #[cfg(windows)]
        bail!("Windows motor-host requires local_runner mode");
        #[cfg(unix)]
        {
            let helper = config.helper()?;
            (config.startup_settings(&helper)?, Arc::new(helper))
        }
    };
    #[cfg(windows)]
    let (broker_endpoint, jwks_url) = (motor_lease::ISSUER.into(), motor_lease::JWKS_URL.into());
    #[cfg(unix)]
    let (broker_endpoint, jwks_url) = if let Some(url) = &config.fake_broker_url {
        motor_host::broker::trusted_override_config(std::path::Path::new(&path))?;
        let endpoint = motor_host::broker::fake_broker_endpoint(url, &config.listen)?;
        tracing::warn!(
            endpoint,
            "QUALIFICATION ONLY: fake broker override enabled; not production admission"
        );
        (
            endpoint.clone(),
            format!("{endpoint}/.well-known/jwks.json"),
        )
    } else {
        (motor_lease::ISSUER.into(), motor_lease::JWKS_URL.into())
    };
    ensure!(!config.host_id.is_empty(), "host_id is empty");
    let (journal, snapshot) = config.open_journal()?;
    #[cfg(windows)]
    ensure!(
        snapshot.per_job == Default::default(),
        "Windows cannot open a helper-backed host ledger"
    );
    let mut host = Host::new(settings, snapshot, Box::new(journal));
    // Starts latched: no lease is admitted until a probe finds the capacity
    // file valid and enough host storage free.
    if config.mode != HostMode::LocalRunner {
        host.enforce_storage();
        // An unusable file is reported by the first probe.
        if let Ok(capacity) = control.capacity() {
            tracing::info!(
                floor_bytes = capacity.storage_margin_bytes,
                "host_storage_floor"
            );
        }
    }
    let runtime = configured_runtime(config.host_id, host, control, broker_endpoint, jwks_url);
    #[cfg(unix)]
    if let Some(resolvers) = config.resolvers {
        runtime.configure_job_resolvers(resolvers.iter().map(ToString::to_string).collect())?;
    }
    runtime
        .fetch_keys
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let startup = runtime.clone();
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        startup.prepare_job_startup()?;
        startup.refresh_keys(0);
        startup.recover()
    })
    .await??;
    let seed = enroll::read_signing_seed(&config.host_signing_key)?;
    let sender = runtime.clone();
    #[cfg(windows)]
    let (broker_stop, stopping) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        #[cfg(unix)]
        let run = motor_host::broker::run;
        #[cfg(windows)]
        let run = |runtime, key, storage| {
            motor_host::broker::run_service(runtime, key, storage, stopping)
        };
        if run(
            sender,
            ed25519_dalek::SigningKey::from_bytes(&seed),
            config.storage,
        )
        .is_err()
        {
            tracing::error!("host_sender_failed");
        }
    });
    runtime.keep_keys_fresh();
    #[cfg(unix)]
    if config.mode == HostMode::PerJob {
        let sampler = runtime.clone();
        std::thread::spawn(move || loop {
            sampler.sample_job_residents(unix_ms());
            std::thread::sleep(Duration::from_secs(1));
        });
    }
    let ticker = runtime.clone();
    std::thread::spawn(move || loop {
        if let Err(error) = ticker.tick(unix_ms()) {
            log_tick_failure(&error);
        }
        std::thread::sleep(Duration::from_millis(100));
    });
    #[cfg(unix)]
    let admin = runtime.clone();
    #[cfg(unix)]
    tokio::spawn(async move {
        if admin_socket(admin, &config.admin_socket).await.is_err() {
            tracing::error!("admin_socket_failed");
        }
    });
    let certs = rustls_pemfile::certs(&mut BufReader::new(File::open(config.certificate)?))
        .collect::<std::io::Result<Vec<_>>>()?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(File::open(config.private_key)?))?
        .context("TLS private key")?;
    let tls = motor_host::tls::server_config(certs, key)?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let ingress = Arc::new(motor_host::ingress::Ingress::default());
    let summary = ingress.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.tick().await;
        loop {
            interval.tick().await;
            summary.summarize();
        }
    });
    #[cfg(windows)]
    if let Some(service) = &service {
        service.ready()?;
    }
    #[cfg(windows)]
    let mut connections = tokio::task::JoinSet::new();
    loop {
        #[cfg(unix)]
        let (socket, peer) = listener.accept().await?;
        #[cfg(windows)]
        let (socket, peer) = tokio::select! {
            biased;
            _ = native_service::stop_requested(service.as_mut()) => break,
            Some(_) = connections.join_next() => continue,
            accepted = listener.accept() => accepted?,
        };
        let Some(slot) = ingress.admit(peer) else {
            drop(socket);
            continue;
        };
        let acceptor = acceptor.clone();
        let runtime = runtime.clone();
        let ingress = ingress.clone();
        let connection = async move {
            let accepted =
                tokio::time::timeout(Duration::from_secs(10), acceptor.accept(socket)).await;
            match accepted {
                Ok(Ok(stream)) => {
                    if let Err(error) = serve_with_slot(runtime, stream, Some(slot)).await {
                        let report = motor_host::server::describe_close(&error);
                        ingress.closed(peer, &report);
                    }
                }
                Ok(Err(_)) => ingress.tls_closed(peer, "invalid TLS handshake"),
                Err(_) => ingress.tls_closed(peer, "timed out"),
            }
        };
        #[cfg(unix)]
        tokio::spawn(connection);
        #[cfg(windows)]
        connections.spawn(connection);
    }
    #[cfg(windows)]
    {
        drop(listener);
        native_service::finish_stop(runtime, connections, broker_stop).await
    }
}

fn version_output(mut args: impl Iterator<Item = std::ffi::OsString>) -> Option<String> {
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--version")) || args.next().is_some() {
        return None;
    }
    Some(format!(
        "motor-host {} {}",
        env!("CARGO_PKG_VERSION"),
        option_env!("MOTOR_BUILD_COMMIT").unwrap_or("unstamped")
    ))
}

fn configured_runtime(
    host_id: String,
    host: Host,
    control: Arc<dyn motor_host::helper::Control>,
    broker_endpoint: String,
    jwks_url: String,
) -> Arc<Runtime> {
    #[cfg(unix)]
    if matches!(host.settings, HostSettings::PerJob(_)) {
        return Runtime::with_broker_and_image_generations(
            host_id,
            host,
            control,
            broker_endpoint,
            jwks_url,
        );
    }
    Runtime::with_broker(host_id, host, control, broker_endpoint, jwks_url)
}

// Validate settings without opening keys, journals or sockets. Installation can
// check a staged configuration even before those resources exist.
fn check_config(path: &std::path::Path) -> Result<()> {
    let config: Config = serde_json::from_reader(BufReader::new(File::open(path)?))?;
    if config.mode == HostMode::LocalRunner {
        config.local_settings()?;
    } else {
        #[cfg(windows)]
        bail!("Windows motor-host requires local_runner mode");
        #[cfg(unix)]
        config.checked_settings(&config.helper()?)?;
    }
    Ok(())
}

fn disable_core_dumps() -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod core_dump_tests {
    use super::*;

    #[test]
    fn host_startup_disables_dumpability() {
        // Isolate the irreversible process setting from other test threads.
        unsafe {
            let child = libc::fork();
            assert!(child >= 0);
            if child == 0 {
                let ok = libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) == 0
                    && disable_core_dumps().is_ok()
                    && libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) == 0;
                libc::_exit(if ok { 0 } else { 1 });
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(child, &mut status, 0), child);
            assert_eq!(status, 0);
        }
    }
}

const KEYGEN_USAGE: &str = "usage: motor-host keygen --signing-key <path> --tls-cert <path> \
                            --tls-key <path> --host-id <id> --endpoint <public IPv4>:<port>\n\
                            or: motor-host keygen --config <local-runner config.json> --endpoint <IPv4>:<port>";
const SHOW_USAGE: &str = "usage: motor-host show-enrollment <config.json> --endpoint <IPv4>:<port>";

/// Parses `--name value` pairs, refusing unknown, repeated or valueless flags.
fn flags(args: &[String], names: &[&str], usage: &str) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let name = flag
            .strip_prefix("--")
            .filter(|name| names.contains(name))
            .with_context(|| format!("unexpected argument {flag:?}\n{usage}"))?;
        let value = args
            .next()
            .with_context(|| format!("{flag} needs a value\n{usage}"))?;
        if values.insert(name.to_owned(), value.clone()).is_some() {
            bail!("{flag} given twice\n{usage}");
        }
    }
    for name in names {
        ensure!(values.contains_key(*name), "missing --{name}\n{usage}");
    }
    Ok(values)
}

fn keygen(args: Vec<String>) -> Result<enroll::Enrollment> {
    if args.chunks(2).any(|pair| pair[0] == "--config") {
        let values = flags(&args, &["config", "endpoint"], KEYGEN_USAGE)?;
        #[cfg(windows)]
        let protected =
            motor_host::windows_state::Tree::for_config(std::path::Path::new(&values["config"]))?;
        let config = enrollment_config(&values["config"])?;
        #[cfg(windows)]
        validate_windows_keys(&protected, &config, false)?;
        let endpoint = local_enrollment_endpoint(&config, &values["endpoint"])?;
        let paths = enroll::KeyPaths {
            signing_key: config.host_signing_key,
            tls_certificate: config.certificate,
            tls_key: config.private_key,
        };
        return enroll::keygen_for(&paths, &config.host_id, endpoint);
    }
    #[cfg(windows)]
    bail!("Windows motor-host keygen requires --config inside the protected host state directory");
    #[cfg(unix)]
    {
        let values = flags(
            &args,
            &["signing-key", "tls-cert", "tls-key", "host-id", "endpoint"],
            KEYGEN_USAGE,
        )?;
        let paths = enroll::KeyPaths {
            signing_key: values["signing-key"].clone().into(),
            tls_certificate: values["tls-cert"].clone().into(),
            tls_key: values["tls-key"].clone().into(),
        };
        let endpoint = enroll::parse_endpoint(&values["endpoint"])?;
        enroll::keygen(&paths, &values["host-id"], endpoint)
    }
}

fn show_enrollment(args: Vec<String>) -> Result<enroll::Enrollment> {
    let (path, rest) = args.split_first().context(SHOW_USAGE)?;
    let values = flags(rest, &["endpoint"], SHOW_USAGE)?;
    #[cfg(windows)]
    let protected = motor_host::windows_state::Tree::for_config(std::path::Path::new(path))?;
    let config = enrollment_config(path)?;
    #[cfg(windows)]
    validate_windows_keys(&protected, &config, true)?;
    if config.mode == HostMode::LocalRunner {
        let target = local_enrollment_endpoint(&config, &values["endpoint"])?;
        return enroll::show_for(
            &config.host_id,
            &config.host_signing_key,
            &config.certificate,
            &config.private_key,
            target,
        );
    }
    enroll::show(
        &config.host_id,
        &config.host_signing_key,
        &config.certificate,
        &config.private_key,
        config
            .listen
            .parse()
            .context("listen must be a socket address")?,
        enroll::parse_endpoint(&values["endpoint"])?,
    )
}

fn enrollment_config(path: &str) -> Result<Config> {
    let config: Config = serde_json::from_reader(BufReader::new(File::open(path)?))?;
    ensure!(
        config.fake_broker_url.is_none(),
        "a config with fake_broker_url is qualification-only and cannot be enrolled"
    );
    Ok(config)
}

#[cfg(windows)]
fn validate_windows_keys(
    tree: &motor_host::windows_state::Tree,
    config: &Config,
    have_keys: bool,
) -> Result<()> {
    for path in [
        &config.host_signing_key,
        &config.private_key,
        &config.certificate,
    ] {
        tree.validate_file(path, have_keys)?;
    }
    Ok(())
}

fn local_enrollment_endpoint(config: &Config, text: &str) -> Result<enroll::EnrollmentEndpoint> {
    ensure!(
        config.mode == HostMode::LocalRunner,
        "enrollment with local settings requires local_runner mode"
    );
    let (settings, _) = config.local_settings()?;
    enroll::EnrollmentEndpoint::local_runner(
        settings.local_runner().expect("local_runner mode"),
        config
            .listen
            .parse()
            .context("listen must be a socket address")?,
        text,
    )
}

fn log_tick_failure(error: &anyhow::Error) {
    // The failed step may return an error that quotes the guest, even if
    // the step's own log entry reported only the error class.
    let report = motor_host::server::describe_close(error);
    tracing::error!(detail = %report.cause, "host_tick_failed");
}

#[cfg(test)]
mod version_tests {
    #[test]
    fn version_is_an_exact_early_flag_and_reports_the_compile_time_stamp() {
        let args = |values: &[&str]| {
            values
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
                .into_iter()
        };
        let output = super::version_output(args(&["--version"])).unwrap();
        assert_eq!(
            output,
            format!(
                "motor-host 0.1.0 {}",
                option_env!("MOTOR_BUILD_COMMIT").unwrap_or("unstamped")
            )
        );
        for values in [
            vec![],
            vec!["host.json"],
            vec!["--version", "host.json"],
            vec!["--version-extra"],
        ] {
            assert!(super::version_output(args(&values)).is_none());
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod config_tests {
    use super::*;
    use serde_json::json;

    struct Control;
    impl motor_host::helper::Control for Control {
        fn available_bytes(&self) -> Result<u64> {
            unreachable!()
        }
        fn host_available_mib(&self) -> Result<u64> {
            Ok(100_000)
        }
        fn online_cpus(&self) -> Result<u32> {
            Ok(2)
        }
    }

    fn config() -> serde_json::Value {
        json!({
            "host_id": "host", "listen": "127.0.0.1:443",
            "certificate": "cert", "private_key": "key", "host_signing_key": "seed",
            "journal_dir": "journal", "helper_socket": "helper.sock", "mode": "per_job",
            "resolvers": ["1.1.1.1"], "admin_socket": "admin.sock", "storage": "storage"
        })
    }

    fn per_job() -> serde_json::Value {
        json!({
            "fork_checkouts": false,
            "vcpu_ceiling": 1, "permit_budget": 4,
            "host_reserve_mib": 1024, "critical_free_mib": 512, "boot_reserve_mib": 256,
            "per_vm_overhead_mib": 128, "reclaim_timeout_ms": 5000,
            "unused_memory_hold_percent": 25,
            "hysteresis_mib": 512, "workspace_disk_cap_bytes": 10737418240_u64,
            "workspace_growth_reservation_bytes": 2147483648_u64,
            "boot_deadline_ms": 30000, "recovery_timeout_ms": 120000,
            "exit_evidence_bound_ms": 10000, "teardown_timeout_ms": 5000
        })
    }

    #[test]
    fn a_missing_or_retired_mode_is_refused_with_the_name_of_the_setting() {
        let mut value = config();
        for (mode, problem) in [
            (None, r#"the setting "mode" is missing"#),
            (Some("tenant"), r#"the setting "mode" is "tenant""#),
            (Some("sandbox"), r#"the setting "mode" is "sandbox""#),
        ] {
            match mode {
                Some(mode) => value["mode"] = json!(mode),
                None => drop(value.as_object_mut().unwrap().remove("mode")),
            }
            // Read it as the server does: from JSON text.
            let error = serde_json::from_str::<Config>(&value.to_string())
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains(problem), "{error}");
            assert!(error.contains(r#"set it to "per_job""#), "{error}");
        }
    }

    #[test]
    fn settings_only_shared_vms_used_are_accepted_and_ignored() {
        let mut value = config();
        value["per_job"] = per_job();
        value["registry_dir"] = json!("missing-registry");
        value["bindings"] = json!("missing-bindings.json");
        let config: Config = serde_json::from_value(value).unwrap();
        config.startup_settings(&Control).unwrap();
    }

    #[test]
    fn a_journal_with_per_job_state_opens_only_in_per_job_mode() {
        use motor_host::journal::Journal;
        let dir = tempfile::tempdir_in(cortexkit_test_support::scratch_root()).unwrap();
        let mut value = config();
        value["journal_dir"] = json!(dir.path());
        let open = |value: &serde_json::Value| {
            let config: Config = serde_json::from_value(value.clone()).unwrap();
            config.open_journal()
        };
        let (mut journal, mut snapshot) = open(&value).unwrap();
        let disk = serde_json::from_value(json!({
            "sub": "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV", "workspace_key_hash": "hash",
            "queue": [], "attached_job": null, "quarantined": false
        }))
        .unwrap();
        snapshot.per_job.disks.insert("disk-1".into(), disk);
        journal.store(&snapshot).unwrap();
        drop(journal);

        value["mode"] = json!("local_runner");
        let error = open(&value).err().unwrap().to_string();
        assert!(error.contains("1 checkout disks"), "{error}");
        assert!(error.contains(r#"set "mode": "per_job""#), "{error}");
        value["mode"] = json!("per_job");
        let (_, kept) = open(&value).unwrap();
        assert!(!kept.per_job.disks["disk-1"].deleted);
    }

    #[test]
    fn per_job_mode_requires_its_settings_object() {
        let mut value = config();
        for settings in [None, Some(serde_json::Value::Null)] {
            if let Some(settings) = settings {
                value["per_job"] = settings;
            }
            let config: Config = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(
                config.startup_settings(&Control).unwrap_err().to_string(),
                "per_job settings are required"
            );
        }
    }

    #[test]
    fn per_job_mode_refuses_each_unset_setting_without_defaults() {
        let mut value = config();
        for field in per_job().as_object().unwrap().keys() {
            for unset in [None, Some(serde_json::Value::Null)] {
                let mut settings = per_job();
                if let Some(unset) = unset {
                    settings[field] = unset;
                } else {
                    settings.as_object_mut().unwrap().remove(field);
                }
                value["per_job"] = settings;
                let error = serde_json::from_value::<Config>(value.clone())
                    .err()
                    .unwrap();
                if value["per_job"].get(field).is_none() {
                    assert!(error
                        .to_string()
                        .contains(&format!("missing field `{field}`")));
                } else {
                    assert!(error.to_string().contains("invalid type: null"));
                }
            }
        }
    }

    #[test]
    fn complete_per_job_config_selects_image_managed_runtime() {
        let mut value = config();
        value["per_job"] = per_job();
        let config: Config = serde_json::from_value(value).unwrap();
        let settings = config.startup_settings(&Control).unwrap();
        let HostSettings::PerJob(ref per_job) = settings else {
            panic!("per-job settings lost")
        };
        assert_eq!(per_job.host_reserve_mib, 1024);
        assert_eq!(per_job.critical_free_mib, 512);
        assert!(!per_job.fork_checkouts);
        assert_eq!(per_job.boot_deadline_ms, 30000);
        assert_eq!(per_job.workspace_disk_cap_bytes, 10737418240);
        assert_eq!(per_job.workspace_growth_reservation_bytes, 2147483648);
        let dir = tempfile::tempdir_in(cortexkit_test_support::scratch_root()).unwrap();
        let (journal, snapshot) = motor_host::journal::FileJournal::open(dir.path()).unwrap();
        let host = Host::new(settings, snapshot, Box::new(journal));
        let runtime = configured_runtime(
            "host".into(),
            host,
            Arc::new(Control),
            "http://broker".into(),
            "http://keys".into(),
        );
        assert_eq!(runtime.broker_endpoint, "http://broker");
        assert_eq!(runtime.jwks_url, "http://keys");
        assert_eq!(
            runtime
                .publish_job_images("gen-1", 0)
                .unwrap_err()
                .to_string(),
            "image publication unavailable"
        );
    }

    #[test]
    fn fork_checkouts_preserves_both_explicit_boolean_settings() {
        for enabled in [false, true] {
            let mut value = config();
            value["mode"] = json!("per_job");
            value["per_job"] = per_job();
            value["per_job"]["fork_checkouts"] = json!(enabled);
            let config: Config = serde_json::from_value(value).unwrap();
            let HostSettings::PerJob(settings) = config.checked_settings(&Control).unwrap() else {
                panic!("per-job settings lost")
            };
            assert_eq!(settings.fork_checkouts, enabled);
        }
    }

    #[test]
    fn per_job_startup_validates_the_controls_online_cpu_count() {
        let mut value = config();
        value["per_job"] = per_job();
        value["per_job"]["vcpu_ceiling"] = json!(3);
        let config: Config = serde_json::from_value(value).unwrap();
        assert_eq!(
            config.startup_settings(&Control).unwrap_err().to_string(),
            "per_job vcpu_ceiling must be between 1 and online CPUs"
        );
    }

    #[test]
    fn config_check_validates_staged_settings_without_starting_or_writing() {
        let root = cortexkit_test_support::scratch_root();
        let dir = tempfile::tempdir_in(root).unwrap();
        let path = dir.path().join("host.json");
        let mut value = config();
        value["journal_dir"] = json!(dir.path().join("uncreated-journal"));
        let write = |value: &serde_json::Value| {
            std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
        };
        write(&value);
        assert_eq!(
            check_config(&path).unwrap_err().to_string(),
            "per_job settings are required"
        );
        value["per_job"] = per_job();
        for field in [
            "vcpu_ceiling",
            "permit_budget",
            "workspace_growth_reservation_bytes",
            "unused_memory_hold_percent",
            "critical_free_mib",
        ] {
            let mut missing = value.clone();
            missing["per_job"].as_object_mut().unwrap().remove(field);
            write(&missing);
            assert!(check_config(&path)
                .unwrap_err()
                .to_string()
                .contains(&format!("missing field `{field}`")));
        }
        value["per_job"]["permit_budget"] = json!(1);
        for percent in [json!(101), json!(256), json!(-1), json!(u64::MAX)] {
            value["per_job"]["unused_memory_hold_percent"] = percent;
            write(&value);
            assert!(check_config(&path)
                .unwrap_err()
                .to_string()
                .contains("per_job.unused_memory_hold_percent"));
        }
        value["per_job"]["unused_memory_hold_percent"] = json!(25);
        write(&value);
        check_config(&path).unwrap();
        assert!(serde_json::from_value::<Config>(value.clone())
            .unwrap()
            .startup_settings(&Control)
            .is_ok());
        for (ceiling, permits, field) in [
            (0, 1, "vcpu_ceiling"),
            (u32::MAX, u32::MAX, "vcpu_ceiling"),
            (1, 0, "permit_budget"),
            (1, u32::MAX, "permit_budget"),
        ] {
            value["per_job"]["vcpu_ceiling"] = json!(ceiling);
            value["per_job"]["permit_budget"] = json!(permits);
            write(&value);
            assert!(check_config(&path).unwrap_err().to_string().contains(field));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn config_check_validates_critical_free_mib() {
        let dir = tempfile::tempdir_in(cortexkit_test_support::scratch_root()).unwrap();
        let path = dir.path().join("host.json");
        let mut value = config();
        value["per_job"] = per_job();
        for critical in [0, 1024, 1025] {
            value["per_job"]["critical_free_mib"] = json!(critical);
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            let error = check_config(&path).unwrap_err().to_string();
            assert!(error.contains("per_job.critical_free_mib"), "{error}");
            assert!(error.contains("greater than 0"), "{error}");
            assert!(error.contains("less than host_reserve_mib"), "{error}");
        }
        for critical in [1, 1023] {
            value["per_job"]["critical_free_mib"] = json!(critical);
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            check_config(&path).unwrap();
        }
    }

    #[test]
    fn config_check_validates_workspace_growth_reservation() {
        let dir = tempfile::tempdir_in(cortexkit_test_support::scratch_root()).unwrap();
        let path = dir.path().join("host.json");
        let mut value = config();
        value["per_job"] = per_job();
        for bytes in [0, 10737418240_u64 + 4096, 4097] {
            value["per_job"]["workspace_growth_reservation_bytes"] = json!(bytes);
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            let error = check_config(&path).unwrap_err().to_string();
            assert!(
                error.contains("workspace_growth_reservation_bytes"),
                "{error}"
            );
            assert!(serde_json::from_value::<Config>(value.clone())
                .unwrap()
                .startup_settings(&Control)
                .is_err());
        }
        for bytes in [4096, 10737418240_u64] {
            value["per_job"]["workspace_growth_reservation_bytes"] = json!(bytes);
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            check_config(&path).unwrap();
        }
    }

    #[test]
    fn mode_and_per_job_settings_reject_unknown_fields_and_values() {
        let mut value = config();
        value["mode"] = json!("unknown");
        assert!(serde_json::from_value::<Config>(value.clone()).is_err());
        value["mode"] = json!("per_job");
        value["per_job"] = per_job();
        value["per_job"]["typo"] = json!(1);
        assert!(serde_json::from_value::<Config>(value).is_err());
    }

    fn local_config() -> serde_json::Value {
        let mut value = config();
        for field in ["helper_socket", "resolvers"] {
            value.as_object_mut().unwrap().remove(field);
        }
        value["mode"] = json!("local_runner");
        value["local_runner"] = json!({
            "platform": motor_host::config::LocalPlatform::native().unwrap().as_str(),
            "accounts": ["acct:01ARZ3NDEKTSV4RRFFQ69G5FAV", "org:01ARZ3NDEKTSV4RRFFQ69G5FAV"],
            "job_channel": "/runner/jobs.sock",
            "event_channel": "/runner/events.sock",
            "admin_channel": "/runner/admin.sock",
        });
        value
    }

    #[test]
    fn settings_backed_keygen_and_show_enroll_the_local_runner_lan_endpoint() {
        let scratch = tempfile::tempdir_in(cortexkit_test_support::scratch_root()).unwrap();
        let config_path = scratch.path().join("host.json");
        let mut settings = local_config();
        settings["listen"] = json!("0.0.0.0:8443");
        for field in ["certificate", "private_key", "host_signing_key"] {
            settings[field] = json!(scratch.path().join(field));
        }
        let write_config = |config: &serde_json::Value| {
            std::fs::write(&config_path, serde_json::to_vec(config).unwrap()).unwrap();
        };
        write_config(&settings);
        let config_path = config_path.to_str().unwrap();
        let run_keygen = |endpoint: &str| {
            keygen(
                ["--config", config_path, "--endpoint", endpoint]
                    .map(str::to_owned)
                    .into(),
            )
        };
        assert!(run_keygen("10.0.0.2:443")
            .unwrap_err()
            .to_string()
            .contains("differs from the listen port"));
        for address in ["127.0.0.1", "169.254.1.1", "100.64.1.1", "198.51.100.1"] {
            let endpoint = format!("{address}:8443");
            assert!(run_keygen(&endpoint).is_err(), "allowed {endpoint}");
        }
        assert!(!scratch.path().join("host_signing_key").exists());

        let made = run_keygen("10.0.0.2:8443").unwrap();
        assert_eq!(
            made.platform,
            settings["local_runner"]["platform"].as_str().unwrap()
        );
        assert!(made.render().contains("endpoint: 10.0.0.2:8443\n"));
        let show = |endpoint: &str| {
            show_enrollment(
                [config_path, "--endpoint", endpoint]
                    .map(str::to_owned)
                    .into(),
            )
        };
        assert_eq!(show("10.0.0.2:8443").unwrap(), made);
        for endpoint in ["172.16.0.2:8443", "192.168.0.2:8443"] {
            assert_eq!(show(endpoint).unwrap().endpoint.to_string(), endpoint);
        }

        settings["mode"] = json!("per_job");
        settings.as_object_mut().unwrap().remove("local_runner");
        write_config(&settings);
        assert!(run_keygen("10.0.0.2:8443").is_err());
        assert!(show("10.0.0.2:8443").is_err());
    }

    #[test]
    fn standalone_keygen_remains_public_ipv4_only() {
        let scratch = tempfile::tempdir_in(cortexkit_test_support::scratch_root()).unwrap();
        let seed = scratch.path().join("seed");
        let certificate = scratch.path().join("cert");
        let key = scratch.path().join("key");
        let run_keygen = |endpoint: &str| {
            keygen(
                [
                    "--signing-key",
                    seed.to_str().unwrap(),
                    "--tls-cert",
                    certificate.to_str().unwrap(),
                    "--tls-key",
                    key.to_str().unwrap(),
                    "--host-id",
                    "legacy",
                    "--endpoint",
                    endpoint,
                ]
                .map(str::to_owned)
                .into(),
            )
        };
        assert!(run_keygen("10.0.0.2:8443")
            .unwrap_err()
            .to_string()
            .contains("public IPv4"));
        assert!(!seed.exists());
        let made = run_keygen("1.2.3.4:8443").unwrap();
        assert_eq!(made.host_id, "legacy");
        assert_eq!(made.platform, "linux-x64");
    }

    #[test]
    fn local_runner_mode_requires_all_settings_and_refuses_legacy_helper_fields() {
        let value = local_config();
        let parsed: Config = serde_json::from_value(value.clone()).unwrap();
        let (settings, _) = parsed.local_settings().unwrap();
        assert!(settings.local_runner().is_some());

        let mut missing = value.clone();
        missing.as_object_mut().unwrap().remove("local_runner");
        let parsed: Config = serde_json::from_value(missing).unwrap();
        assert_eq!(
            parsed.checked_settings(&Control).unwrap_err().to_string(),
            "local_runner settings are required"
        );
        for field in value["local_runner"].as_object().unwrap().keys() {
            let mut missing = value.clone();
            missing["local_runner"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            let error = serde_json::from_value::<Config>(missing).err().unwrap();
            assert!(error
                .to_string()
                .contains(&format!("missing field `{field}`")));
        }
        for field in ["helper_socket", "registry_dir", "bindings", "resolvers"] {
            let mut with_helper = value.clone();
            with_helper[field] = config().get(field).cloned().unwrap_or(json!("path"));
            let parsed: Config = serde_json::from_value(with_helper).unwrap();
            assert_eq!(
                parsed.checked_settings(&Control).unwrap_err().to_string(),
                format!("{field} is not allowed in local_runner mode")
            );
        }
        for field in ["helper_socket", "resolvers"] {
            let mut missing = config();
            missing.as_object_mut().unwrap().remove(field);
            let parsed: Config = serde_json::from_value(missing).unwrap();
            assert_eq!(
                parsed.checked_settings(&Control).unwrap_err().to_string(),
                format!("missing field `{field}`")
            );
        }
    }

    #[test]
    fn local_runner_mode_rejects_bad_platform_accounts_and_unknown_fields() {
        let mut value = local_config();
        value["local_runner"]["typo"] = json!(true);
        assert!(serde_json::from_value::<Config>(value)
            .err()
            .unwrap()
            .to_string()
            .contains("unknown field `typo`"));

        let mut value = local_config();
        value["local_runner"]["platform"] = json!("other");
        assert!(serde_json::from_value::<Config>(value)
            .err()
            .unwrap()
            .to_string()
            .contains("unknown variant `other`"));

        let mut value = local_config();
        let native = value["local_runner"]["platform"].as_str().unwrap();
        value["local_runner"]["platform"] = json!(if native == "linux-x64" {
            "macos-arm64"
        } else {
            "linux-x64"
        });
        let parsed: Config = serde_json::from_value(value).unwrap();
        assert!(parsed
            .checked_settings(&Control)
            .unwrap_err()
            .to_string()
            .contains("does not match the machine"));

        for (accounts, error) in [
            (json!([]), "accounts is empty"),
            (json!(["acct:invalid"]), "with a ULID"),
        ] {
            let mut value = local_config();
            value["local_runner"]["accounts"] = accounts;
            let parsed: Config = serde_json::from_value(value).unwrap();
            assert!(parsed
                .checked_settings(&Control)
                .unwrap_err()
                .to_string()
                .contains(error));
        }
    }
}
