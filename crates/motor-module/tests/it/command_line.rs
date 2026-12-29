use std::{
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};

use cortexkit_test_support::{ckdev_binary, ScratchDir};
use serde_json::{json, Value};
use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::{authenticate_server, read_frame, write_frame};
use tokio::{net::TcpListener, process::Command};

const JOB: &str = "00000000-0000-4000-8000-000000000001";

struct Cli {
    scratch: ScratchDir,
    listener: TcpListener,
    connection: subc_transport::ConnectionInfo,
}

impl Cli {
    async fn new() -> Self {
        let scratch = ScratchDir::new("ck-motor-cli");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let info = subc_transport::ConnectionInfo {
            schema: subc_transport::SCHEMA_VERSION,
            wire_version: None,
            endpoints: vec![subc_transport::Endpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            }],
            key: subc_transport::generate_key().unwrap(),
            daemon_id: subc_transport::generate_daemon_id().unwrap(),
            pid: std::process::id(),
            // The SDK opens routes without a project only from this version on.
            daemon_ver: "0.39.0".into(),
        };
        let path = scratch.path().join("connection.json");
        #[cfg(unix)]
        let connection = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .mode(0o600)
                .write(true)
                .create_new(true)
                .open(path)
        };
        #[cfg(windows)]
        let connection = subc_os::windows_acl::create_private_file(&path);
        let connection = connection.unwrap();
        serde_json::to_writer(connection, &info).unwrap();
        Self {
            scratch,
            listener,
            connection: info,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let home = self.scratch.path();
        let mut command = Command::new(ckdev_binary(Path::new(env!("CARGO_BIN_EXE_ck-motor"))));
        command
            .args(args)
            .current_dir(home)
            .env("HOME", home)
            .env("XDG_DATA_HOME", home)
            .env("XDG_CONFIG_HOME", home)
            .env("SUBC_CONNECTION_FILE", home.join("connection.json"))
            .env_remove("SUBC_LAUNCH_NONCE")
            .env_remove("SUBC_LAUNCH_NONCE_FD")
            .kill_on_drop(true);
        command
    }

    async fn offline(&self, args: &[&str]) -> Output {
        self.offline_to(args, Stdio::piped()).await
    }

    async fn output_to(&self, args: &[&str], stdout: Stdio) -> Output {
        tokio::time::timeout(
            Duration::from_secs(10),
            self.command(args)
                .stdout(stdout)
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
                .wait_with_output(),
        )
        .await
        .unwrap_or_else(|_| panic!("{args:?} did not exit"))
        .unwrap()
    }

    async fn offline_to(&self, args: &[&str], stdout: Stdio) -> Output {
        tokio::select! {
            biased;
            connection = self.listener.accept() => panic!("{args:?} contacted the daemon: {connection:?}"),
            output = self.output_to(args, stdout) => output,
        }
    }

    async fn online_to(&self, args: &[&str], refusal: Option<&str>, stdout: Stdio) -> Output {
        tokio::select! {
            () = serve(self, refusal) => unreachable!(),
            output = self.output_to(args, stdout) => output,
        }
    }
}

fn closed_reader() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    // Close the read end before spawning, so the first write cannot race it.
    drop(reader);
    writer.into()
}

fn assert_output_error(args: &[&str], output: Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
    assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
    assert!(!stderr.is_empty(), "{args:?}: no output error diagnostic");
}

#[tokio::test]
async fn human_help_version_and_settings_succeed_with_a_closed_reader() {
    let cli = Cli::new().await;
    std::fs::write(cli.scratch.path().join("settings.jsonc"), "{}").unwrap();
    for args in [
        &[][..],
        &["run", "--help"],
        &["doctor", "--help"],
        &["--version"],
        &["--check-settings", "settings.jsonc"],
    ] {
        let output = cli.offline_to(args, closed_reader()).await;
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    }
    let output = cli.offline(&["--check-settings", "settings.jsonc"]).await;
    assert_eq!(output.stdout, b"settings ok\n");
}

#[tokio::test]
async fn required_documents_fail_without_panicking_if_the_reader_is_closed() {
    let cli = Cli::new().await;
    for command in ["--ck-domain", "--causes", "--manifest", "--print-manifest"] {
        let args = [command];
        assert_output_error(&args, cli.offline_to(&args, closed_reader()).await);
    }
}

#[tokio::test]
async fn list_distinguishes_human_and_required_output() {
    let cli = Cli::new().await;
    let refusal = Some("set `admit_direct_exec` to `true`");
    let output = cli.online_to(&["list"], refusal, closed_reader()).await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");

    let args = ["list", "--json"];
    let output = cli.online_to(&args, refusal, Stdio::piped()).await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, b"{\"builds\":[]}\n");
    assert_output_error(&args, cli.online_to(&args, refusal, closed_reader()).await);
}

#[tokio::test]
async fn attach_status_requires_its_json_to_reach_the_reader() {
    let cli = Cli::new().await;
    std::fs::write(cli.scratch.path().join("secret"), "private").unwrap();
    let args = ["attach", JOB, "--status", "--secret-file=secret"];
    let output = cli.online_to(&args, None, Stdio::piped()).await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stdout.ends_with(b"\n"));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["job_id"],
        JOB
    );
    assert_output_error(&args, cli.online_to(&args, None, closed_reader()).await);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_full_device_is_an_error_even_for_human_help() {
    let cli = Cli::new().await;
    let args = ["--help"];
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = cli.offline_to(&args, full.into()).await;
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("os error 28"),
        "{output:?}"
    );
    assert_output_error(&args, output);
}

/// The start of [`JOB`], as the list shows it.
const SHORT: &str = "00000000-0000";

/// A CortexKit service whose ck-motor knows only [`JOB`], which has ended. With
/// a `refusal` its `admit_direct_exec` is off, and it opens a route only for the
/// list. Runs until it is dropped.
async fn serve(cli: &Cli, refusal: Option<&str>) {
    loop {
        let (mut stream, _) = cli.listener.accept().await.unwrap();
        let connection = &cli.connection;
        authenticate_server(
            &mut stream,
            &connection.key,
            &connection.daemon_id,
            &connection.daemon_ver,
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        while let Ok(Some(frame)) = read_frame(&mut stream).await {
            if frame.header.ty != FrameType::Request {
                continue;
            }
            let request: Value = serde_json::from_slice(&frame.body).unwrap();
            let op = request["op"].as_str().unwrap();
            let reply = match op {
                "server.describe" => Ok(json!({
                    "op":op, "protocol_ver":1, "subc_ops":[], "capabilities":[],
                    "connected_clients":1
                })),
                "catalog.list" => Ok(json!({
                    "op":op, "generation":1, "subc_ops":[],
                    "modules":[{
                        "module_id":"motor", "module_version":"1.0.0", "ready":true,
                        "roles":[], "control_ops":[],
                        "capabilities":{
                            "provides":["exec-remote/v1"], "requires":[], "must_never_reach":[]
                        },
                    }]
                })),
                "route.open"
                    if refusal.is_none() || request["identity"]["harness"] == "ck-motor-list" =>
                {
                    Ok(json!({"op":op, "route_channel":7, "route_epoch":1}))
                }
                "route.open" => Err(json!({"code":"motor_direct_refused", "message":refusal})),
                "hosted.list" => Ok(json!({"builds":[]})),
                "hosted.find_job" if request["params"]["job_id"] == SHORT => {
                    Ok(json!({"job_id":JOB}))
                }
                "hosted.find_job" => {
                    Err(json!({"code":"motor_job_not_found", "message":"no such build"}))
                }
                "exec.status" => {
                    assert_eq!(request["params"]["job_id"], JOB);
                    assert_eq!(request["direct_secret"], "private");
                    let ended = motor_protocol::Outcome::Exit { code: 0 };
                    let id = JOB.parse().unwrap();
                    let terminal = motor_protocol::TerminalRecord::new(id, ended, 0, 0, 0);
                    Ok(json!({"job_id":JOB, "state":"terminal", "terminal":terminal}))
                }
                _ => panic!("unexpected {request}"),
            };
            let (ty, body) = match reply {
                Ok(body) => (FrameType::Response, body),
                Err(body) => (FrameType::Error, body),
            };
            let reply = Frame::build(
                ty,
                Flags::new(false, Priority::Interactive, false),
                frame.header.channel,
                frame.header.epoch,
                frame.header.corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            // The command may be gone after its last answer.
            if write_frame(&mut stream, &reply).await.is_err() {
                break;
            }
        }
    }
}

#[tokio::test]
async fn the_list_works_while_direct_runs_are_off_and_other_commands_name_the_setting() {
    let cli = Cli::new().await;
    let refusal = "set `admit_direct_exec` to `true`";
    for (args, code, out, err) in [
        (
            &["list"][..],
            0,
            "No builds are waiting or running.\n",
            String::new(),
        ),
        (
            &["cancel", JOB, "--any"],
            200,
            "",
            format!("ck motor cancel: {refusal}\n"),
        ),
        (
            &["first", JOB],
            200,
            "",
            format!("ck motor first: {refusal}\n"),
        ),
    ] {
        let output = tokio::select! {
            () = serve(&cli, Some(refusal)) => unreachable!(),
            output = tokio::time::timeout(
                Duration::from_secs(60),
                cli.command(args).env_remove("AFT_GH_SHIM_WORKER").output(),
            ) => output.unwrap().unwrap(),
        };
        assert_eq!(String::from_utf8_lossy(&output.stderr), err, "{args:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), out, "{args:?}");
        assert_eq!(output.status.code(), Some(code), "{args:?}");
    }
}

#[tokio::test]
async fn cancel_and_attach_take_the_shortened_id_and_name_any() {
    const ANY: &str = "to end a build that another program on this computer started, use --any";
    let cli = Cli::new().await;
    let run = |args: Vec<&'static str>, worker: &'static str| {
        let mut command = cli.command(&args);
        command
            .env("AFT_GH_SHIM_WORKER", worker)
            .stdin(std::process::Stdio::null());
        let cli = &cli;
        async move {
            tokio::select! {
                () = serve(cli, None) => unreachable!(),
                output = tokio::time::timeout(Duration::from_secs(60), command.output()) => {
                    let output = output.unwrap().unwrap();
                    let text = |bytes| String::from_utf8(bytes).unwrap();
                    (output.status.code().unwrap(), text(output.stdout), text(output.stderr))
                }
            }
        }
    };
    std::fs::write(cli.scratch.path().join("secret"), "private").unwrap();
    let secret = "--secret-file=secret";
    let (code, out, err) = run(vec!["cancel", SHORT, "--force", secret], "0").await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, format!("already finished: exit 0 (job_id={JOB})\n"));
    let (code, out, err) = run(vec!["attach", SHORT, "--status", secret], "0").await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["job_id"], JOB);

    for command in ["cancel", "attach"] {
        let unknown = run(vec![command, "00000000-0001", secret], "0").await;
        let said = format!("ck motor {command}: no such build\n");
        assert_eq!(unknown, (200, String::new(), said));
    }
    // An agent started the job, so no secret is saved here.
    for (worker, named) in [("0", true), ("1", false)] {
        let (code, _, err) = run(vec!["cancel", SHORT], worker).await;
        assert_eq!(code, 204, "{err}");
        assert!(err.contains(&format!("no saved secret for {JOB}")), "{err}");
        assert_eq!(err.contains(ANY), named, "{err}");
        let (code, _, err) = run(vec!["cancel", "01a2b1f1"], worker).await;
        assert_eq!(code, 204, "{err}");
        assert!(err.contains("at least its first 13 characters"), "{err}");
        assert_eq!(err.contains(ANY), named, "{err}");
    }
}

#[tokio::test]
async fn help_walks_every_command_path_without_contacting_the_daemon() {
    let cli = Cli::new().await;
    let connection_path = cli.scratch.path().join("connection.json");
    let connection = connection_path.to_str().unwrap();
    let paths: &[(&[&str], &str, &[&str])] = &[
        (&["hosted-check"], "ck motor hosted-check", &["--json"]),
        (
            &["hosted-fence-probe"],
            "ck motor hosted-fence-probe",
            &["--json"],
        ),
        (
            &["run"],
            "ck motor run",
            &["--net", "--placement", "--record-file"],
        ),
        (
            &["attach"],
            "ck motor attach",
            &["--secret-file", "--status"],
        ),
        (
            &["cancel"],
            "ck motor cancel",
            &["--secret-file", "--force", "--any"],
        ),
        (&["list"], "ck motor list", &["--platform", "--json"]),
        (&["first"], "ck motor first", &[]),
        (&[], "ck motor [", &[]),
        (
            &["store-checkpoint"],
            "ck-motor store-checkpoint",
            &["--root"],
        ),
        (&["--manifest"], "ck-motor --manifest", &["--json"]),
        (&["--causes"], "ck-motor --causes", &["--json"]),
        (
            &["--print-manifest"],
            "ck-motor --print-manifest",
            &["--json"],
        ),
        (&["--version"], "ck-motor --version", &[]),
        (&["--ck-domain"], "ck-motor --ck-domain", &[]),
        (&["--check-settings"], "ck-motor --check-settings", &[]),
        (
            &["--subc", connection],
            "ck-motor --subc",
            &["--config", "--dev-config"],
        ),
        (&["--config"], "ck-motor --subc", &["--subc", "--config"]),
        (
            &["--dev-config"],
            "ck-motor --subc",
            &["--subc", "--dev-config"],
        ),
    ];
    let mut failures = Vec::new();
    for (path, usage, options) in paths {
        for help in ["--help", "-h"] {
            for trailing in [vec![help], vec!["--bogus", help, "extra"]] {
                let args: Vec<_> = path.iter().copied().chain(trailing).collect();
                let output = cli.offline(&args).await;
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !output.status.success()
                    || !stderr.is_empty()
                    || !stdout.starts_with(&format!("usage: {usage}"))
                {
                    failures.push(format!(
                        "{args:?}: status {:?}; stdout begins {:?}; stderr begins {:?}",
                        output.status.code(),
                        stdout.lines().next(),
                        stderr.lines().next()
                    ));
                    continue;
                }
                assert!(
                    !stdout.contains("daemon"),
                    "{args:?}: customers read about \"the CortexKit service\""
                );
                for option in options.iter().copied().chain(["-h, --help"]) {
                    assert!(
                        stdout.lines().any(|line| line.starts_with("  ")
                            && line.trim_start().starts_with(option)
                            && line.trim_start().contains("  ")),
                        "{args:?}: missing description for {option}"
                    );
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Only accounts that the broker allows may put a build first, so the overview
/// that every customer reads doesn't offer it. Whoever knows it gets its help.
#[tokio::test]
async fn the_overview_leaves_out_only_the_command_that_customers_may_not_use() {
    let cli = Cli::new().await;
    for args in [&[][..], &["help"], &["--help"]] {
        let output = cli.offline(args).await;
        let overview = String::from_utf8(output.stdout).unwrap();
        for shown in ["run", "attach", "cancel", "list", "hosted-check"] {
            assert!(
                overview.contains(&format!("\n  ck motor {shown} ")),
                "{shown} is missing in {overview}"
            );
        }
        assert!(!overview.contains("first"), "{overview}");
    }
    let output = cli.offline(&["first", "--help"]).await;
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("Put a waiting build before"), "{help}");
}

fn assert_usage_error(args: &[&str], output: Output, help: &str, message: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(204), "{args:?}: {stderr}");
    assert!(output.stdout.is_empty(), "{args:?}: unexpected stdout");
    assert_eq!(stderr.lines().count(), 1, "{args:?}: {stderr}");
    assert!(stderr.contains(message), "{args:?}: {stderr}");
    assert!(
        stderr.ends_with(&format!("Try '{help} --help'.\n")),
        "{args:?}: {stderr}"
    );
}

#[tokio::test]
async fn bad_arguments_name_the_option_or_command_and_point_to_its_help() {
    let cli = Cli::new().await;
    let cases: &[(&[&str], &str, &str)] = &[
        (&["--bogus"], "ck motor", "--bogus"),
        (&["frobnicate"], "ck motor", "frobnicate"),
        (&["run", "--bogus", "--", "true"], "ck motor run", "--bogus"),
        (
            &["run", "--timeout", "bad", "--", "true"],
            "ck motor run",
            "--timeout",
        ),
        (
            &["hosted-check", "--bogus"],
            "ck motor hosted-check",
            "--bogus",
        ),
        (
            &["hosted-fence-probe", "release", "host/vm", "--bogus"],
            "ck motor hosted-fence-probe",
            "--bogus",
        ),
        (&["attach", JOB, "--bogus"], "ck motor attach", "--bogus"),
        (&["cancel", "--bogus"], "ck motor cancel", "--bogus"),
        (
            &["cancel", "--any", "01a29e4b"],
            "ck motor cancel",
            "at least its first 13 characters",
        ),
        (&["list", "--bogus"], "ck motor list", "--bogus"),
        (&["list", JOB], "ck motor list", "only --platform NAME"),
        (
            &["--json", "list", "--platform", "bsd"],
            "ck motor list",
            "linux, windows or macos",
        ),
        (&["first", JOB, "--bogus"], "ck motor first", "--bogus"),
        (&["first"], "ck motor first", "exactly one JOB_ID"),
        (
            &["first", "01a29e4b"],
            "ck motor first",
            "at least its first 13 characters",
        ),
        (
            &["store-checkpoint", "--bogus"],
            "ck-motor store-checkpoint",
            "--bogus",
        ),
        (
            &["--subc", "connection.json", "--bogus"],
            "ck-motor --subc",
            "--bogus",
        ),
        (
            &["--check-settings", "settings.jsonc", "--bogus"],
            "ck-motor --check-settings",
            "--bogus",
        ),
        (&["--manifest", "--bogus"], "ck-motor --manifest", "--bogus"),
        (&["--causes", "--bogus"], "ck-motor --causes", "--bogus"),
        (
            &["--version", "extra"],
            "ck-motor --version",
            "unexpected argument",
        ),
    ];
    for (args, help, message) in cases {
        assert_usage_error(args, cli.offline(args).await, help, message);
    }
}

#[tokio::test]
async fn a_worker_shell_is_told_who_may_put_a_build_first() {
    let cli = Cli::new().await;
    for id in [JOB, "01A29E4B-4FA9"] {
        let output = tokio::select! {
            biased;
            _ = cli.listener.accept() => panic!("a refused command contacted the daemon"),
            output = cli
                .command(&["first", id])
                .env("AFT_GH_SHIM_WORKER", "1")
                .output() => output.unwrap(),
        };
        assert_eq!(output.status.code(), Some(204));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!("ck motor first: ask the Fonso you work for to put this build first (ck motor first {id})\n")
        );
    }
}

#[tokio::test]
async fn a_worker_shell_may_list_builds_but_not_end_those_of_others() {
    let cli = Cli::new().await;
    let output = tokio::select! {
        biased;
        _ = cli.listener.accept() => panic!("a refused command contacted the daemon"),
        output = cli
            .command(&["cancel", JOB, "--any"])
            .env("AFT_GH_SHIM_WORKER", "1")
            .output() => output.unwrap(),
    };
    assert_eq!(output.status.code(), Some(204));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("ck motor cancel: ask the Fonso you work for to end this build (ck motor cancel {JOB} --any)\n")
    );
    let mut list = cli.command(&["list"]);
    list.env("AFT_GH_SHIM_WORKER", "1");
    let mut list = list.spawn().unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        tokio::select! {
            biased;
            connection = cli.listener.accept() => drop(connection.unwrap()),
            status = list.wait() => panic!("list ended before asking ck-motor: {status:?}"),
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unsupported_json_is_refused_by_name_in_both_positions() {
    let cli = Cli::new().await;
    for (command, tail, help) in [
        ("run", &["--", "true"][..], "ck motor run"),
        ("attach", &[JOB], "ck motor attach"),
        ("cancel", &[JOB], "ck motor cancel"),
        ("first", &[JOB], "ck motor first"),
        (
            "store-checkpoint",
            &["--root", "missing"],
            "ck-motor store-checkpoint",
        ),
        ("--version", &[], "ck-motor --version"),
        ("--ck-domain", &[], "ck-motor --ck-domain"),
        (
            "--check-settings",
            &["no-settings"],
            "ck-motor --check-settings",
        ),
        ("--subc", &["connection.json"], "ck-motor --subc"),
    ] {
        for prefix in [["--json", command], [command, "--json"]] {
            let args: Vec<_> = prefix.into_iter().chain(tail.iter().copied()).collect();
            let output = cli.offline(&args).await;
            if command == "attach" {
                assert!(String::from_utf8_lossy(&output.stderr).contains("--status"));
            }
            assert_usage_error(&args, output, help, "--json is not supported");
        }
    }
    let args = ["--json"];
    assert_usage_error(
        &args,
        cli.offline(&args).await,
        "ck motor",
        "--json is not supported",
    );
}

#[tokio::test]
async fn binary_queries_work_without_the_daemon() {
    let cli = Cli::new().await;
    let causes = motor_module::causes::list();
    causes.check().unwrap();
    for args in [
        &["--causes"][..],
        &["--json", "--causes"],
        &["--causes", "--json"],
    ] {
        let output = cli.offline(args).await;
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, causes.to_json().as_bytes());
    }
    for command in ["--manifest", "--print-manifest"] {
        let output = cli.offline(&[command]).await;
        assert!(output.status.success());
        let expected: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(expected["provenance"].is_object());
        for args in [["--json", command], [command, "--json"]] {
            let output = cli.offline(&args).await;
            assert!(output.status.success(), "{args:?}: {output:?}");
            assert!(output.stderr.is_empty());
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
                expected
            );
        }
    }
    let output = cli.offline(&["--version"]).await;
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).starts_with(env!("CARGO_PKG_VERSION")));
    let output = cli.offline(&["--ck-domain"]).await;
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).lines().count(), 1);
}

#[tokio::test]
async fn hosted_json_aliases_reach_the_daemon_like_the_default_mode() {
    let cli = Cli::new().await;
    for (command, tail) in [
        ("hosted-check", &[][..]),
        ("hosted-fence-probe", &["release", "host/vm"][..]),
    ] {
        for prefix in [
            vec![command],
            vec!["--json", command],
            vec![command, "--json"],
        ] {
            let args: Vec<_> = prefix.into_iter().chain(tail.iter().copied()).collect();
            // Closing the connection before the handshake gives the normal
            // module-unavailable result without running a daemon or a booking.
            let mut reached = 0;
            let output = tokio::time::timeout(Duration::from_secs(60), async {
                let mut child = cli.command(&args);
                // The client may connect again after a closed connection. Left
                // unanswered, that attempt would wait in the listener's backlog.
                let refuse = async {
                    loop {
                        drop(cli.listener.accept().await.unwrap());
                        reached += 1;
                    }
                };
                tokio::select! {
                    output = child.output() => output.unwrap(),
                    () = refuse => unreachable!(),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{args:?} did not reach the daemon and exit"));
            assert!(reached > 0, "{args:?} did not reach the daemon");
            assert_eq!(output.status.code(), Some(200), "{args:?}: {output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stderr).trim_end(),
                format!("{command}: module unavailable")
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn an_attach_without_a_daemon_ends_on_an_interrupt() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let cli = Cli::new().await;
    std::fs::remove_file(cli.scratch.path().join("connection.json")).unwrap();
    let secret = cli.scratch.path().join("secret");
    std::fs::write(&secret, "private").unwrap();
    let mut attach = cli
        .command(&["attach", JOB, "--secret-file", secret.to_str().unwrap()])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(attach.stderr.take().unwrap()).lines();
    let limit = Duration::from_secs(10);
    let waiting = tokio::time::timeout(limit, lines.next_line()).await;
    let waiting = waiting.unwrap().unwrap().unwrap();
    assert!(waiting.contains("waiting for ck-motor"), "{waiting}");
    let pid = attach.id().unwrap().to_string();
    let sent = Command::new("kill").args(["-INT", &pid]).status().await;
    assert!(sent.unwrap().success());
    let ended = tokio::time::timeout(limit, attach.wait()).await;
    assert_eq!(ended.unwrap().unwrap().code(), Some(201));
}
