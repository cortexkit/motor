use motor_module::{
    cli::{self, Command, HEADLINE},
    module::{manifest, Handler, DEFAULT_MODULE_ID},
    DevConfig,
};
use std::{io, path::PathBuf, process::ExitCode, sync::Arc};

#[cfg(not(windows))]
fn main() -> ExitCode {
    start()
}

/// Windows gives a program's first thread 1 MiB of stack, macOS and Linux 8 MiB.
/// Following a job through a retry nests deeply enough to need more than 1 MiB.
#[cfg(windows)]
fn main() -> ExitCode {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(start)
        .expect("start the main thread")
        .join()
        .unwrap_or(ExitCode::FAILURE)
}

fn start() -> ExitCode {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.next_if(|arg| arg == "doctor").is_some() {
        return motor_module::doctor::run(&args.collect::<Vec<_>>());
    }
    let (command, args) = match cli::dispatch(std::env::args().skip(1).collect()) {
        Ok(invocation) => invocation,
        Err(status) => return ExitCode::from(status),
    };
    match execute(command, &args) {
        Ok(status) => ExitCode::from(status),
        Err(error) => {
            cortexkit_cli_output::errln!("ck-motor: {error}");
            ExitCode::FAILURE
        }
    }
}

fn execute(command: Command, args: &[String]) -> Result<u8, Box<dyn std::error::Error>> {
    match command {
        Command::Top => unreachable!("top-level help exits before dispatch"),
        Command::Doctor => unreachable!("doctor dispatches before the normal CLI"),
        Command::Domain | Command::Version | Command::Manifest | Command::Causes => {
            if !args.is_empty() {
                return Ok(command.usage_error(cli::unexpected_args(args, "unexpected argument")));
            }
            match command {
                Command::Domain => {
                    cortexkit_cli_output::write_all(format!("{HEADLINE}\n").as_bytes())?
                }
                Command::Version => return Ok(command.report(&format!("{}\n", binary_version()))),
                Command::Manifest => print_manifest(&mut io::stdout().lock())?,
                Command::Causes => cortexkit_cli_output::write_all(
                    motor_module::causes::list().to_json().as_bytes(),
                )?,
                _ => unreachable!(),
            }
            Ok(0)
        }
        Command::StoreCheckpoint => {
            let _ = motor_module::logging::init();
            Ok(cli::store_checkpoint_main(args))
        }
        Command::CheckSettings => {
            let [path] = args else {
                return Ok(command.usage_error(cli::unexpected_args(
                    args,
                    "--check-settings needs one file",
                )));
            };
            match motor_module::check_settings_file(std::path::Path::new(path)) {
                Ok(()) => Ok(command.report("settings ok\n")),
                Err(reasons) => {
                    for reason in reasons {
                        eprintln!("{reason}");
                    }
                    Ok(1)
                }
            }
        }
        Command::Launch | Command::PrintManifest => {
            let launch = match cli::parse_launch_args(args) {
                Ok(launch) => launch,
                Err(message) => return Ok(command.usage_error(message)),
            };
            if launch.print_manifest {
                print_manifest(&mut io::stdout().lock())?;
                return Ok(0);
            }
            let user_file = PathBuf::from(cortexkit_store_types::resolve_config_home())
                .join("cortexkit/motor.jsonc");
            // The daemon passes --config so older binaries still find their settings
            // when reinstalled. This build checks the path but gets settings from the daemon.
            if let Err(message) = validate_config_path(launch.config_path.as_deref(), &user_file) {
                return Ok(command.usage_error(message));
            }
            if launch.dev_config_path.as_deref() == Some(user_file.as_path()) {
                return Ok(command
                    .usage_error("--dev-config must not name the settings file that the CortexKit service manages"));
            }
            serve(launch, user_file)?;
            Ok(0)
        }
        Command::Run
        | Command::Attach
        | Command::Cancel
        | Command::First
        | Command::List
        | Command::HostedCheck
        | Command::HostedFenceProbe => Ok(execute_motor_command(command, args)),
    }
}

#[tokio::main]
async fn execute_motor_command(command: Command, args: &[String]) -> u8 {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    match command {
        Command::Run => cli::main(args).await,
        Command::HostedCheck => cli::hosted_check_main(args).await,
        Command::HostedFenceProbe => cli::hosted_fence_probe_main(args).await,
        Command::Attach => cli::attach_main(args).await,
        Command::Cancel => cli::cancel_main(args).await,
        Command::First => cli::first::main(args).await,
        Command::List => cli::list::main(args).await,
        _ => unreachable!("not a motor command"),
    }
}

#[tokio::main]
async fn serve(
    launch: cli::LaunchArgs,
    user_file: PathBuf,
) -> Result<(), Box<dyn std::error::Error>> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // Consume the daemon nonce pipe before spawning git or SSH children.
    let _ = subc_os::launch_nonce()?;
    // Without a subscriber every tracing event (including the unreachable
    // refusal diagnostics) is silently discarded; route them to stderr, which
    // the daemon captures as this module's log.
    if let Err(error) = motor_module::logging::init() {
        eprintln!("[ck-motor] logging unavailable: {error}");
    }
    let id = std::env::var("SUBC_MODULE_ID").unwrap_or_else(|_| DEFAULT_MODULE_ID.into());
    let manifest = manifest(&id);
    let connection = launch.connection.expect("launch arguments require --subc");
    let dev_config = match launch.dev_config_path.as_deref() {
        Some(path) => DevConfig::load(path)?,
        None => DevConfig::default(),
    };
    let resolver = Arc::new(motor_module::vault::VaultResolver::new(connection.clone()));
    let handler = Handler::new(dev_config.into_config())
        .with_managed_settings(user_file)?
        .with_module_id(id.clone())
        .with_module_secrets(resolver)
        .with_account_tokens(Arc::new(motor_module::AccountTokens::new(
            connection.clone(),
            id.clone(),
        )))
        .with_engram_catalog();
    // On Windows the daemon ends the connection instead of sending a signal, and
    // `serving` returns. Signals still arrive when a person started the module.
    let mut signals = motor_module::stop_signals::StopSignals::listen()?;
    let result = tokio::select! {
        result = async {
            let (handle, serving) = subc_client_rs::serve_with_handle(&connection, manifest, handler.clone()).await?;
            handler.set_module_handle(handle);
            serving.await
        } => result,
        _ = signals.recv() => Ok(()),
    };
    // The SDK's end hook covers normal GOODBYE/EOF; this also covers wire errors.
    handler.shutdown().await;
    result?;
    Ok(())
}

fn validate_config_path(
    path: Option<&std::path::Path>,
    user_file: &std::path::Path,
) -> io::Result<()> {
    if !user_file.is_absolute() {
        return Err(io::Error::other(
            "Remote Builds requires an absolute CortexKit config home",
        ));
    }
    if let Some(path) = path.filter(|path| *path != user_file) {
        return Err(io::Error::other(format!(
            "--config names {}, but the CortexKit service manages the settings file {}",
            path.display(),
            user_file.display(),
        )));
    }
    Ok(())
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

fn print_manifest(output: &mut impl io::Write) -> Result<(), Box<dyn std::error::Error>> {
    let module_id = std::env::var("SUBC_MODULE_ID").unwrap_or_else(|_| DEFAULT_MODULE_ID.into());
    let manifest = manifest(&module_id);
    serde_json::to_writer(&mut *output, &manifest)?;
    writeln!(output)?;
    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{binary_version, print_manifest};

    #[test]
    fn version_includes_package_version_and_build_commit() {
        let commit = option_env!("MOTOR_BUILD_COMMIT").unwrap_or("unknown commit");
        assert_eq!(
            binary_version(),
            format!("{} ({commit})", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn manifest_option_prints_valid_json_with_provenance() {
        let mut output = Vec::new();
        print_manifest(&mut output).unwrap();

        let manifest: serde_json::Value = serde_json::from_slice(&output).unwrap();
        let provenance = manifest["provenance"].as_object().unwrap();
        assert!(
            provenance.contains_key("build_git_sha")
                || provenance.contains_key("build_git_sha_absence_reason")
        );
    }
}
