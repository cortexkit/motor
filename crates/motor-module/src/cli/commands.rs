use std::{
    io::{self, Write},
    path::PathBuf,
};

use cortexkit_cli_output::{errln, Report};

use super::{ATTACH_DETAILS, CANCEL_DETAILS, EXIT_USAGE, RUN_DETAILS};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Top,
    Run,
    Attach,
    Cancel,
    First,
    List,
    HostedCheck,
    HostedFenceProbe,
    StoreCheckpoint,
    Doctor,
    Launch,
    Manifest,
    Causes,
    PrintManifest,
    Version,
    Domain,
    CheckSettings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OptionKey {
    Vcpus,
    Memory,
    Platform,
    Net,
    Offline,
    Sibling,
    Env,
    Timeout,
    QueueWait,
    Cwd,
    ReturnPath,
    ReturnMaxBytes,
    SecretFile,
    RecordFile,
    AllowSpill,
    Hosted,
    BoatOnly,
    Placement,
    Status,
    Force,
    Any,
    Json,
    Root,
    Subc,
    Config,
    DevConfig,
    PrintManifest,
}

pub(super) struct OptionSpec {
    pub key: OptionKey,
    name: &'static str,
    pub value: Option<&'static str>,
    description: &'static str,
}

const fn value(
    key: OptionKey,
    name: &'static str,
    value: &'static str,
    description: &'static str,
) -> OptionSpec {
    OptionSpec {
        key,
        name,
        value: Some(value),
        description,
    }
}

const fn flag(key: OptionKey, name: &'static str, description: &'static str) -> OptionSpec {
    OptionSpec {
        key,
        name,
        value: None,
        description,
    }
}

use OptionKey as O;

const SECRET_FILE: OptionSpec = value(
    O::SecretFile,
    "--secret-file",
    "PATH",
    "read the reattach secret from this file",
);
const PRINT_MANIFEST: OptionSpec = flag(
    O::PrintManifest,
    "--print-manifest",
    "print the module manifest as JSON instead of starting the module",
);

#[derive(Clone, Copy)]
enum Json {
    Refuse,
    Unchanged,
    Use(&'static str),
    /// The command itself chooses between its text and its JSON.
    Offered,
}

struct Spec {
    command: Command,
    name: &'static str,
    motor: bool,
    synopsis: &'static str,
    summary: &'static str,
    options: &'static [OptionSpec],
    details: &'static str,
    json: Json,
    /// Whether `ck motor --help` names the command. Its own `--help` always works.
    in_overview: bool,
}

impl Spec {
    const fn new(
        command: Command,
        name: &'static str,
        synopsis: &'static str,
        summary: &'static str,
    ) -> Self {
        Self {
            command,
            name,
            synopsis,
            summary,
            motor: false,
            options: &[],
            details: "",
            json: Json::Refuse,
            in_overview: true,
        }
    }

    fn path(&self) -> String {
        let program = if self.motor { "ck motor" } else { "ck-motor" };
        if self.name.is_empty() {
            program.into()
        } else {
            format!("{program} {}", self.name)
        }
    }
}

const COMMANDS: &[Spec] = &[
    Spec { motor: true, ..Spec::new(Command::Top, "", "[COMMAND]", "Run commands on the remote build server.") },
    Spec {
        motor: true,
        options: &[
            value(O::Vcpus, "--vcpus", "N", "vCPUs to reserve (the runner's default when omitted)"),
            value(O::Memory, "--memory", "N", "Linux: memory to reserve in GiB (server default if omitted). The job may use extra memory when available. Windows: minimum job VM size in GiB. macOS: up to 6 GiB; always reserves the 6 GiB VM."),
            value(O::Platform, "--platform", "NAME", "linux (default), windows or macos"),
            flag(O::Net, "--net", "request outbound IPv4 internet for a Linux job"),
            flag(O::Offline, "--offline", "run this Linux job without internet access, whatever the settings say"),
            value(O::Sibling, "--sibling", "PATH", "also send this sibling repository (repeatable)"),
            value(O::Env, "--env", "NAME=VALUE", "set a forwarded environment variable for the job (repeatable)"),
            value(O::Timeout, "--timeout", "SECONDS", "stop the command after this long (default 3600, at most 7200; the configured cap may be lower)"),
            value(O::QueueWait, "--queue-wait", "N", "seconds the job may wait for a runner before it is refused (default 43200)"),
            value(O::Cwd, "--cwd", "PATH", "directory to run in; its git checkout is the workspace"),
            value(O::ReturnPath, "--return-path", "PATH", "return this absolute workspace file (repeatable, at most 64)"),
            value(O::ReturnMaxBytes, "--return-max-bytes", "N", "cap total returned raw bytes (default 10485760, at most 134217728 with large returns, or 262144 on legacy runners)"),
            value(O::SecretFile, "--secret-file", "PATH", "save the reattach secret in this new 0600 file"),
            value(O::RecordFile, "--record-file", "PATH", "save stream records as JSONL in this new 0600 file (output may be sensitive)"),
            flag(O::AllowSpill, "--allow-spill", "allow an offline Linux job to use overflow capacity without giving up gate priority"),
            flag(O::Hosted, "--hosted", "operator probe: if the broker has no free capacity, fail without waiting, even with --queue-wait. Omit --hosted to queue normally."),
            flag(O::BoatOnly, "--boat-only", "send one spill-eligible Linux job to Boat; requires an account allowed Boat-only leases"),
            value(O::Placement, "--placement", "HOST/VM", "request a preferred Linux host and VM without overflow; check the reported placement"),
        ],
        details: RUN_DETAILS,
        ..Spec::new(Command::Run, "run", "[OPTIONS] -- COMMAND...", "Submit a job and stream its output.")
    },
    Spec {
        motor: true,
        options: &[SECRET_FILE, flag(O::Status, "--status", "print job status as JSON without streaming")],
        details: ATTACH_DETAILS,
        json: Json::Use("use --status for JSON job status"),
        ..Spec::new(Command::Attach, "attach", "JOB_ID [--secret-file PATH] [--status]", "Reconnect to a job or check its status.")
    },
    Spec {
        motor: true,
        options: &[SECRET_FILE, flag(O::Force, "--force", "skip the submitting-checkout check"), flag(O::Any, super::cancel_any::ANY, "end a build that something else on this computer started; needs no secret and works from any folder")],
        details: CANCEL_DETAILS,
        ..Spec::new(Command::Cancel, "cancel", "JOB_ID [--force] [--secret-file PATH] | JOB_ID --any", "Ask the module to stop a job.")
    },
    Spec {
        motor: true,
        options: &[
            value(O::Platform, "--platform", "NAME", "only builds for linux, windows or macos"),
            flag(O::Json, "--json", "print one JSON object instead of the table"),
        ],
        details: super::list::DETAILS,
        json: Json::Offered,
        ..Spec::new(Command::List, "list", "[--platform NAME] [--json]", "Show this computer's waiting and running builds.")
    },
    Spec {
        motor: true,
        details: super::first::DETAILS,
        // Only accounts that the broker allows may use it, so customers don't
        // get it offered.
        in_overview: false,
        ..Spec::new(Command::First, "first", "JOB_ID", "Put a waiting build before its project's other waiting builds.")
    },
    Spec {
        motor: true,
        json: Json::Unchanged,
        ..Spec::new(Command::HostedCheck, "hosted-check", "", "Check hosted credentials without booking capacity; prints JSON.")
    },
    Spec {
        motor: true,
        json: Json::Unchanged,
        ..Spec::new(Command::HostedFenceProbe, "hosted-fence-probe", "release|replace HOST/VM", "Probe release or replacement of an unconnected hosted booking; prints JSON.")
    },
    Spec {
        options: &[
            value(O::Subc, "--subc", "FILE", "start the module with this connection file of the CortexKit service"),
            value(O::Config, "--config", "FILE", "check the path of the settings file that the CortexKit service manages, for rollback compatibility"),
            value(O::DevConfig, "--dev-config", "FILE", "load a separate development configuration"),
            PRINT_MANIFEST,
        ],
        json: Json::Use("use --print-manifest to print the module manifest as JSON"),
        ..Spec::new(Command::Launch, "--subc", "FILE [--config FILE] [--dev-config FILE]", "Launch the module under the CortexKit service.")
    },
    Spec {
        json: Json::Unchanged,
        ..Spec::new(Command::Manifest, "--manifest", "", "Print the module manifest as JSON.")
    },
    Spec {
        json: Json::Unchanged,
        ..Spec::new(Command::Causes, "--causes", "", "Print the list of causes that Remote Builds can report as JSON.")
    },
    Spec {
        json: Json::Unchanged,
        ..Spec::new(Command::PrintManifest, PRINT_MANIFEST.name, "", "Print the module manifest as JSON (legacy spelling).")
    },
    Spec::new(Command::Version, "--version", "", "Print the version and build commit."),
    Spec::new(Command::Domain, "--ck-domain", "", "Print the command description for the ck launcher."),
    Spec::new(Command::CheckSettings, "--check-settings", "FILE", "Validate a candidate settings file without contacting the CortexKit service."),
    Spec::new(Command::Doctor, "doctor", "manifest|check|fix", "Check the local job store and disk space without contacting the CortexKit service."),
    Spec {
        options: &[value(O::Root, "--root", "STORE_DIR", "directory containing the existing store and journal")],
        ..Spec::new(Command::StoreCheckpoint, "store-checkpoint", "--root STORE_DIR", "Export a compatible checkpoint from an offline store.")
    },
];

impl Command {
    fn spec(self) -> &'static Spec {
        COMMANDS
            .iter()
            .find(|spec| spec.command == self)
            .expect("command has a help entry")
    }

    pub(super) fn option(self, name: &str) -> Option<&'static OptionSpec> {
        self.spec()
            .options
            .iter()
            .find(|option| option.name == name)
    }

    pub fn help(self) -> String {
        use std::fmt::Write as _;

        let spec = self.spec();
        let mut help = format!("usage: {}", spec.path());
        if !spec.synopsis.is_empty() {
            let _ = write!(help, " {}", spec.synopsis);
        }
        let _ = write!(help, "\n\n{}\n", spec.summary);
        if self == Self::Top {
            for (heading, motor) in [
                ("Commands", true),
                ("For the CortexKit service and operators", false),
            ] {
                let _ = writeln!(help, "\n{heading}:");
                for entry in COMMANDS.iter().filter(|entry| {
                    entry.command != Self::Top && entry.motor == motor && entry.in_overview
                }) {
                    let synopsis = if entry.synopsis.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", entry.synopsis)
                    };
                    let _ = writeln!(help, "  {}{synopsis}  {}", entry.path(), entry.summary);
                }
            }
        }
        let _ = writeln!(help, "\nOptions:\n  -h, --help  show this usage and exit");
        if matches!(spec.json, Json::Unchanged) {
            let _ = writeln!(
                help,
                "  --json  keep the default JSON output (also accepted before {})",
                spec.name
            );
        }
        for option in spec.options {
            let _ = write!(help, "  {}", option.name);
            if let Some(value) = option.value {
                let _ = write!(help, " {value}");
            }
            let _ = writeln!(help, "  {}", option.description);
        }
        if !spec.details.is_empty() {
            let _ = writeln!(help, "\n{}", spec.details);
        }
        help
    }

    pub fn usage_error(self, message: impl std::fmt::Display) -> u8 {
        let path = self.spec().path();
        let message = message
            .to_string()
            .replace('\n', "\\n")
            .replace('\r', "\\r");
        eprintln!("{path}: {message}. Try '{path} --help'.");
        EXIT_USAGE
    }

    pub fn report(self, text: &str) -> u8 {
        let mut out = Report::new(io::stdout().lock());
        match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
            Ok(()) => 0,
            Err(error) => {
                errln!("{}: could not write output: {error}", self.spec().path());
                1
            }
        }
    }

    pub(super) fn json_status(
        self,
        mut out: impl Write,
        mut err: impl Write,
        value: &impl serde::Serialize,
        status: u8,
    ) -> u8 {
        let written = serde_json::to_writer(&mut out, value).and_then(|()| {
            writeln!(out)
                .and_then(|()| out.flush())
                .map_err(serde_json::Error::io)
        });
        if let Err(error) = written {
            let _ = writeln!(
                err,
                "{}: could not write output: {error}",
                self.spec().path()
            );
            // Keep a failed operation's status; a successful operation must
            // also fail if its result cannot be delivered.
            return status.max(1);
        }
        status
    }
}

fn command_for(word: &str) -> Option<Command> {
    COMMANDS
        .iter()
        .find(|spec| !spec.name.is_empty() && spec.name == word)
        .map(|spec| spec.command)
        .or_else(|| Command::Launch.option(word).map(|_| Command::Launch))
}

fn option_words(args: &[String], command: Command) -> &[String] {
    // The run delimiter belongs to the CLI; everything after it is the job's argv.
    if command == Command::Run {
        &args[..args
            .iter()
            .position(|word| word == "--")
            .unwrap_or(args.len())]
    } else {
        args
    }
}

pub(super) fn has_help(args: &[String], command: Command) -> bool {
    option_words(args, command)
        .iter()
        .any(|word| matches!(word.as_str(), "-h" | "--help"))
}

/// Select the command and handle help and JSON before doing any command work.
pub fn dispatch(mut args: Vec<String>) -> Result<(Command, Vec<String>), u8> {
    let first = args.iter().position(|word| word != "--json");
    let command = first.and_then(|index| command_for(&args[index]));
    let help_command = command
        .or_else(|| {
            // Help still applies to a known command after a stray leading flag.
            args.iter()
                .take_while(|word| *word != "--")
                .find(|word| !word.starts_with('-') || command_for(word).is_some())
                .and_then(|word| command_for(word))
        })
        .unwrap_or(Command::Top);
    if args.is_empty() || args == ["help"] || has_help(&args, help_command) {
        return Err(help_command.report(&help_command.help()));
    }
    let level = command.unwrap_or(Command::Top);
    let end = option_words(&args, level).len();
    if args[..end].iter().any(|word| word == "--json") {
        let json =
            if level == Command::Launch && args.iter().any(|word| word == PRINT_MANIFEST.name) {
                Json::Unchanged
            } else {
                level.spec().json
            };
        match json {
            Json::Refuse => return Err(level.usage_error("--json is not supported")),
            Json::Use(hint) => {
                return Err(level.usage_error(format_args!("--json is not supported; {hint}")))
            }
            Json::Unchanged => args.retain(|word| word != "--json"),
            Json::Offered => {
                // It may stand before the command name, which is removed below.
                args.retain(|word| word != "--json");
                args.push("--json".into());
            }
        }
    }
    if let Some(command) = command {
        if !matches!(command, Command::Launch | Command::PrintManifest) {
            args.remove(0);
        }
        return Ok((command, args));
    }
    let word = &args[0];
    Err(Command::Top.usage_error(if word.starts_with('-') {
        unknown_option(word)
    } else {
        format!("unknown command {word:?}")
    }))
}

pub(super) fn unknown_option(word: &str) -> String {
    // Report the option name, never a possible secret passed as an inline value.
    let name = word.split_once('=').map_or(word, |(name, _)| name);
    format!("unknown option {name}")
}

/// Explain unexpected arguments without echoing any option values.
pub fn unexpected_args(args: &[String], expected: &str) -> String {
    args.iter()
        .find(|word| word.starts_with('-'))
        .map_or_else(|| expected.into(), |word| unknown_option(word))
}

#[derive(Default)]
pub struct LaunchArgs {
    pub connection: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub dev_config_path: Option<PathBuf>,
    pub print_manifest: bool,
}

pub fn parse_launch_args(args: &[String]) -> Result<LaunchArgs, String> {
    let mut parsed = LaunchArgs::default();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let option = Command::Launch
            .option(word)
            .ok_or_else(|| unknown_option(word))?;
        let target = match option.key {
            O::Subc => &mut parsed.connection,
            O::Config => &mut parsed.config_path,
            O::DevConfig => &mut parsed.dev_config_path,
            O::PrintManifest => {
                parsed.print_manifest = true;
                continue;
            }
            _ => unreachable!("not a module-launch option"),
        };
        let path = words.next().ok_or_else(|| format!("{word} needs a path"))?;
        *target = Some(path.into());
    }
    if !parsed.print_manifest && parsed.connection.is_none() {
        return Err("--subc needs a path".into());
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FlushFails(Vec<u8>);

    impl Write for FlushFails {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("flush failed"))
        }
    }

    #[test]
    fn structured_status_checks_flush_without_replacing_a_refusal() {
        for (original, expected) in [(0, 1), (200, 200)] {
            let mut out = FlushFails::default();
            let mut err = Vec::new();
            let code = Command::HostedFenceProbe.json_status(
                &mut out,
                &mut err,
                &serde_json::json!({"status": "refused"}),
                original,
            );
            assert_eq!(code, expected);
            assert_eq!(out.0, b"{\"status\":\"refused\"}\n");
            assert_eq!(
                err,
                b"ck motor hosted-fence-probe: could not write output: flush failed\n"
            );
        }
    }
}
