use motor_module::{
    module::{manifest, Handler, DEFAULT_MODULE_ID},
    DevConfig,
};
use std::{io, path::PathBuf, sync::Arc};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if version_requested(&args) {
        println!("{}", binary_version());
        return Ok(());
    }
    if print_manifest(&args, &mut io::stdout().lock())? {
        return Ok(());
    }
    // `ck motor ...` runs this binary as a command-line tool. The daemon
    // starts the module with `--subc FILE`, never with these first words, so
    // the module start below is unchanged.
    match args.first().map(String::as_str) {
        Some("--ck-domain") if args.len() == 1 => {
            println!("{}", motor_module::cli::HEADLINE);
            return Ok(());
        }
        Some("store-checkpoint") => {
            let _ = motor_module::logging::init();
            std::process::exit(motor_module::cli::store_checkpoint_main(&args[1..]).into())
        }
        Some("run") => std::process::exit(motor_module::cli::main(&args[1..]).await.into()),
        Some("hosted-check") => std::process::exit(
            motor_module::cli::hosted_check_main(&args[1..])
                .await
                .into(),
        ),
        Some("hosted-fence-probe") => std::process::exit(
            motor_module::cli::hosted_fence_probe_main(&args[1..])
                .await
                .into(),
        ),
        Some("attach") => {
            std::process::exit(motor_module::cli::attach_main(&args[1..]).await.into())
        }
        Some("cancel") => {
            std::process::exit(motor_module::cli::cancel_main(&args[1..]).await.into())
        }
        // Checks a candidate settings file before it replaces the managed one.
        Some("--check-settings") => {
            let [_, path] = args.as_slice() else {
                return Err(io::Error::other("usage: ck-motor --check-settings FILE").into());
            };
            match motor_module::check_settings_file(std::path::Path::new(path)) {
                Ok(()) => {
                    println!("settings ok");
                    return Ok(());
                }
                Err(reasons) => {
                    for reason in reasons {
                        eprintln!("{reason}");
                    }
                    std::process::exit(1);
                }
            }
        }
        // `ck motor`, `ck motor --help` and `ck motor help` all land here; the
        // daemon always passes --subc, so none of these can be a module start.
        None | Some("--help" | "-h" | "help") if args.len() <= 1 => {
            println!("{}", motor_module::cli::TOP_HELP);
            return Ok(());
        }
        _ => {}
    }
    // Consume the daemon nonce pipe before spawning git or SSH children.
    let _ = subc_os::launch_nonce()?;
    // Without a subscriber every tracing event (including the unreachable
    // refusal diagnostics) is silently discarded; route them to stderr, which
    // the daemon captures as this module's log.
    if let Err(error) = motor_module::logging::init() {
        eprintln!("[ck-motor] logging unavailable: {error}");
    }
    let mut args = args.into_iter();
    let mut connection = None;
    let mut config_path = None;
    let mut dev_config_path = None;
    let mut print = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--subc" => {
                connection = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| io::Error::other("--subc needs a path"))?,
                ))
            }
            "--config" => {
                // The daemon's registration still passes the settings file so
                // that rolling back to an earlier ck-motor, which reads it,
                // keeps working. This build only checks that it names the
                // managed file; the daemon reads the file and sends settings.
                config_path = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| io::Error::other("--config needs a path"))?,
                ))
            }
            "--dev-config" => {
                dev_config_path =
                    Some(PathBuf::from(args.next().ok_or_else(|| {
                        io::Error::other("--dev-config needs a path")
                    })?))
            }
            "--print-manifest" => print = true,
            _ => return Err(io::Error::other(format!("unknown option {arg}")).into()),
        }
    }
    let id = std::env::var("SUBC_MODULE_ID").unwrap_or_else(|_| DEFAULT_MODULE_ID.into());
    let manifest = manifest(&id);
    if print {
        println!("{}", serde_json::to_string(&manifest)?);
        return Ok(());
    }
    let user_file =
        PathBuf::from(cortexkit_store_types::resolve_config_home()).join("cortexkit/motor.jsonc");
    validate_config_path(config_path.as_deref(), &user_file)?;
    let connection = connection.ok_or_else(|| {
        io::Error::other("usage: ck-motor --subc FILE [--config FILE] [--dev-config FILE]")
    })?;
    let dev_config = match dev_config_path.as_deref() {
        Some(path) if path == user_file => {
            return Err(io::Error::other(
                "--dev-config must not name the daemon-managed settings file",
            )
            .into())
        }
        Some(path) => DevConfig::load(path)?,
        None => DevConfig::default(),
    };
    let resolver = Arc::new(motor_module::vault::VaultResolver::new(connection.clone()));
    let handler = Handler::new(dev_config.into_config())
        .with_managed_settings(user_file)?
        .with_module_id(id.clone())
        .with_credentials(resolver.clone())
        .with_module_secrets(resolver)
        .with_account_tokens(Arc::new(motor_module::AccountTokens::new(
            connection.clone(),
            id.clone(),
        )))
        .with_engram_catalog();
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let result = tokio::select! {
        result = async {
            let (handle, serving) = subc_client_rs::serve_with_handle(&connection, manifest, handler.clone()).await?;
            handler.set_module_handle(handle);
            serving.await
        } => result,
        _ = terminate.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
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
            "--config names {}, but the daemon-managed settings file is {}",
            path.display(),
            user_file.display(),
        )));
    }
    Ok(())
}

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

fn print_manifest(
    args: &[String],
    output: &mut impl io::Write,
) -> Result<bool, Box<dyn std::error::Error>> {
    if args != ["--manifest"] {
        return Ok(false);
    }
    let module_id = std::env::var("SUBC_MODULE_ID").unwrap_or_else(|_| DEFAULT_MODULE_ID.into());
    let manifest = motor_module::module::manifest(&module_id);
    serde_json::to_writer(&mut *output, &manifest)?;
    writeln!(output)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{binary_version, print_manifest, version_requested};

    #[test]
    fn version_argument_is_recognized_without_daemon_arguments() {
        assert!(version_requested(&["--version".into()]));
        assert!(!version_requested(&[]));
        assert!(!version_requested(&["--version".into(), "extra".into()]));
        let commit = option_env!("MOTOR_BUILD_COMMIT").unwrap_or("unknown commit");
        assert_eq!(
            binary_version(),
            format!("{} ({commit})", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn manifest_option_prints_valid_json_with_provenance() {
        let mut output = Vec::new();
        assert!(print_manifest(&["--manifest".into()], &mut output).unwrap());

        let manifest: serde_json::Value = serde_json::from_slice(&output).unwrap();
        let provenance = manifest["provenance"].as_object().unwrap();
        assert!(
            provenance.contains_key("build_git_sha")
                || provenance.contains_key("build_git_sha_absence_reason")
        );
        assert!(!print_manifest(&[], &mut Vec::new()).unwrap());
    }
}
