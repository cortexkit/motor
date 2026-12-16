use anyhow::{bail, ensure, Context, Result};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use ed25519_dalek::SigningKey;
use motor_lease::{Claims, Prelude, Purpose, RequesterJwk, Version1};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};
use windows_service::{
    service::{Service, ServiceAccess, ServiceState},
    service_manager::{ServiceManager, ServiceManagerAccess},
};

use crate::server::{read_frame, unix_ms, write_frame};

#[derive(Deserialize)]
struct Fixture {
    endpoint: String,
    spki_sha256: String,
    requester_seed: PathBuf,
    run_token: String,
    attach_token: Option<String>,
    workspace: String,
}

fn fixture() -> Result<Fixture> {
    // Keep signed lease tokens out of the command line and test output. The operator
    // provides a private fixture with live, broker-issued leases.
    let path = std::env::var_os("MOTOR_TEST_WINDOWS_HOST_FIXTURE")
        .context("set MOTOR_TEST_WINDOWS_HOST_FIXTURE to the private fixture JSON path")?;
    serde_json::from_slice(&fs::read(path)?).context("read operator fixture")
}

fn service(name: &str, access: ServiceAccess) -> Result<Service> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    Ok(manager.open_service(name, access | ServiceAccess::QUERY_STATUS)?)
}

fn runner_pid() -> Result<u32> {
    let status = service("MotorRunner", ServiceAccess::empty())?.query_status()?;
    ensure!(
        status.current_state == ServiceState::Running,
        "MotorRunner must be running"
    );
    status
        .process_id
        .filter(|pid| *pid != 0)
        .context("MotorRunner has no PID")
}

async fn wait_for(service: &Service, desired: ServiceState) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if service.query_status()?.current_state == desired {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("MotorHost did not reach expected SCM state")?
}

#[derive(Debug)]
struct HostPin(String, rustls::crypto::WebPkiSupportedAlgorithms);

impl rustls::client::danger::ServerCertVerifier for HostPin {
    fn verify_server_cert(
        &self,
        cert: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if crate::enroll::spki_sha256(cert).ok().as_ref() != Some(&self.0) {
            return Err(rustls::Error::General("unexpected MotorHost SPKI".into()));
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, signature, &self.1)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, signature, &self.1)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.1.supported_schemes()
    }
}

type Client = tokio_rustls::client::TlsStream<TcpStream>;

async fn admit(f: &Fixture, token: &str, started: bool) -> Result<(Client, Claims)> {
    let seed: [u8; 32] = fs::read(&f.requester_seed)?
        .try_into()
        .ok()
        .context("requester seed must contain 32 bytes")?;
    let key = SigningKey::from_bytes(&seed);
    let claims: Claims = serde_json::from_slice(
        &URL_SAFE_NO_PAD.decode(token.split('.').nth(1).context("missing JWT payload")?)?,
    )?;
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let pin = HostPin(
        f.spki_sha256.clone(),
        provider.signature_verification_algorithms,
    );
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(pin))
        .with_no_client_auth();
    let mut client = tokio_rustls::TlsConnector::from(Arc::new(tls))
        .connect(
            "motorhost".try_into()?,
            TcpStream::connect(&f.endpoint).await?,
        )
        .await?;
    write_frame(
        &mut client,
        &serde_json::to_value(Prelude::LeaseHello {
            v: Version1,
            token: token.to_owned(),
            requester_jwk: RequesterJwk::from_key(&key.verifying_key()),
        })?,
    )
    .await?;
    let Prelude::Challenge(challenge) = serde_json::from_value(read_frame(&mut client).await?)?
    else {
        bail!("operator lease did not receive a challenge");
    };
    let sig = motor_lease::sign_challenge(&challenge, &claims, &key, unix_ms() / 1000)?;
    write_frame(
        &mut client,
        &serde_json::to_value(Prelude::ChallengeResponse { sig })?,
    )
    .await?;
    let admitted = read_frame(&mut client).await?;
    ensure!(
        admitted["type"] == "lease_ok",
        "operator lease refused: {}",
        admitted["reason"]
    );
    write_frame(
        &mut client,
        &json!({"type":"hello","protocol_version":1,"started":started}),
    )
    .await?;
    ensure!(
        read_frame(&mut client).await?["type"] == "hello",
        "runner did not echo hello"
    );
    Ok((client, claims))
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git").current_dir(path).args(args).output()?;
    ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

async fn submit(client: &mut Client, f: &Fixture, claims: &Claims, command: &str) -> Result<()> {
    let scratch = tempfile::tempdir_in(cortexkit_test_support::scratch_root())?;
    let source = scratch.path();
    git(source, &["init", "-q"])?;
    fs::write(source.join("marker"), "motor-host operator fixture\n")?;
    git(source, &["add", "marker"])?;
    git(
        source,
        &[
            "-c",
            "user.name=Motor Host Test",
            "-c",
            "user.email=motor@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ],
    )?;
    let commit = git(source, &["rev-parse", "HEAD"])?;
    let tree = git(source, &["rev-parse", "HEAD^{tree}"])?;
    let reference = format!("refs/ck-motor/{}/snapshot", claims.jti);
    git(source, &["update-ref", &reference, "HEAD"])?;
    git(source, &["bundle", "create", "source.bundle", &reference])?;
    let bundle = fs::read(source.join("source.bundle"))?;
    write_frame(
        client,
        &json!({"type":"run", "job_id":claims.jti, "platform":"windows",
        "workspace_key":f.workspace, "repository_root":f.workspace, "cwd":f.workspace,
        "command":command, "env":{}, "weight_hint":claims.vcpus, "timeout":claims.max_s,
        "queue_wait_limit_s":30, "snapshot_commit":commit, "tree_hash":tree,
        "integration_tip":commit, "siblings":[], "bundles":[{"index":0,"repository":f.workspace,
            "length":bundle.len(),"sha256":motor_lease::sha256_hex(&bundle)}]}),
    )
    .await?;
    let accepted = read_frame(client).await?;
    ensure!(
        accepted["type"] == "accepted",
        "runner did not accept operator job: {accepted}"
    );
    write_frame(
        client,
        &json!({"type":"bundle_chunk", "index":0, "offset":0, "data":STANDARD.encode(bundle)}),
    )
    .await
}

async fn next_frame(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<Value> {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let frame = read_frame(reader);
    tokio::pin!(frame);
    loop {
        tokio::select! {
            biased;
            frame = &mut frame => return frame,
            _ = tick.tick() => write_frame(writer, &json!({"type":"heartbeat"})).await?,
        }
    }
}

async fn expect_terminal(client: &mut Client, job: &str, marker: &str) -> Result<()> {
    let (mut reader, mut writer) = tokio::io::split(client);
    let mut output = Vec::new();
    loop {
        let frame = next_frame(&mut reader, &mut writer).await?;
        ensure!(frame["type"] != "refusal", "runner refused: {frame}");
        if frame["type"] == "output" {
            output.extend(STANDARD.decode(frame["bytes"].as_str().context("output bytes")?)?);
        }
        if frame["type"] == "terminal" {
            ensure!(
                frame["job_id"] == job && frame["outcome"] == json!({"type":"exit","code":0}),
                "unexpected job terminal: {frame}"
            );
            ensure!(
                String::from_utf8_lossy(&output).contains(marker),
                "job did not produce its expected stdout marker"
            );
            ensure!(
                read_frame(&mut reader).await?["type"] == "hosted_terminal",
                "host did not settle terminal"
            );
            writer.shutdown().await?;
            return Ok(());
        }
    }
}

#[tokio::test]
#[ignore = "operator: enrolled MotorHost and MotorRunner, qualified Windows VM, live Run lease"]
async fn operator_windows_tls_job_through_motor_runner_pipes() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(240), async {
        let pid = runner_pid()?;
        let f = fixture()?;
        let (mut client, claims) = admit(&f, &f.run_token, true).await?;
        ensure!(claims.purpose == Purpose::Run, "expected Run lease");
        submit(
            &mut client,
            &f,
            &claims,
            "test -f marker && printf 'motor-host-pipe-ok\\n'",
        )
        .await?;
        expect_terminal(&mut client, &claims.jti, "motor-host-pipe-ok").await?;
        ensure!(
            runner_pid()? == pid,
            "MotorRunner process changed during relay"
        );
        Ok(())
    })
    .await
    .context("Windows TLS relay timed out")?
}

#[tokio::test]
#[ignore = "operator: a running MotorRunner service for PID comparison"]
async fn operator_windows_squatted_channels_receive_no_frame() -> Result<()> {
    use crate::{
        config::{LocalPlatform, LocalRunnerSettings},
        helper::Control,
        local_runner::LocalRunner,
    };
    use tokio::{io::AsyncReadExt, net::windows::named_pipe::ServerOptions};

    ensure!(
        runner_pid()? != std::process::id(),
        "test must not be the runner process"
    );
    let prefix = format!(r"\\.\pipe\motor-host-acl-test-{}", uuid::Uuid::now_v7());
    let settings = LocalRunnerSettings {
        platform: LocalPlatform::WindowsX64,
        accounts: Vec::new(),
        job_channel: format!("{prefix}-jobs").into(),
        event_channel: format!("{prefix}-events").into(),
        admin_channel: format!("{prefix}-admin").into(),
        report_reservation: false,
    };
    for (port, name) in [
        (52, &settings.job_channel),
        (53, &settings.event_channel),
        (54, &settings.admin_channel),
    ] {
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(name)?;
        let runner = LocalRunner::new(&settings);
        let attempt = async {
            tokio::task::spawn_blocking(move || {
                if port == 54 {
                    runner
                        .admin("operator", &json!({"op":"status"}))
                        .map(|_| ())
                } else {
                    let mut stream = runner.relay("operator", port)?;
                    crate::helper::write_json(&mut stream, &json!({"type":"operator_probe"}))
                }
            })
            .await
        };
        // The pipe exists, permits this client to connect, and returns a real
        // server PID. Only the comparison with the running service can refuse it.
        let (connected, attempted) = tokio::join!(
            biased;
            tokio::time::timeout(Duration::from_secs(5), server.connect()),
            attempt,
        );
        connected??;
        let error = attempted?
            .err()
            .context("opened a pipe owned by the operator test")?;
        ensure!(
            error
                .to_string()
                .contains("not owned by the running MotorRunner"),
            "wrong pipe refusal: {error:#}"
        );
        match tokio::time::timeout(Duration::from_secs(5), server.read(&mut [0])).await? {
            Ok(0) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::NotConnected
                ) => {}
            other => bail!("non-MotorRunner pipe did not close without a frame: {other:?}"),
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "operator: dedicated enrolled MotorHost; stops and restarts it during a real Windows job"]
async fn operator_windows_service_stop_detaches_and_restart_reattaches() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(300), async {
        let pid = runner_pid()?;
        let host = service("MotorHost", ServiceAccess::STOP | ServiceAccess::START)?;
        let f = fixture()?;
        let attach = f
            .attach_token
            .as_ref()
            .context("fixture needs a fresh Attach lease for the same job")?;
        let (mut client, claims) = admit(&f, &f.run_token, true).await?;
        ensure!(
            claims.purpose == Purpose::Run && claims.max_s >= 120,
            "need a Run lease with at least 120 seconds of job runtime"
        );
        submit(
            &mut client,
            &f,
            &claims,
            "test -f marker && sleep 45 && printf 'motor-host-resumed-ok\\n'",
        )
        .await?;
        let (mut reader, mut writer) = tokio::io::split(&mut client);
        let cursor = loop {
            let frame = next_frame(&mut reader, &mut writer).await?;
            ensure!(
                frame["type"] != "refusal" && frame["type"] != "terminal",
                "job did not start: {frame}"
            );
            if frame["type"] == "started" {
                break frame["seq"].as_u64().context("started sequence")? + 1;
            }
        };
        let stopping = tokio::time::Instant::now();
        host.stop()?;
        // Keep the caller alive while Windows stops the service. An early
        // disconnect would not prove the relay was detached by MotorHost.
        while let Ok(frame) = next_frame(&mut reader, &mut writer).await {
            ensure!(
                frame["type"] != "terminal",
                "job finished before stop detached it"
            );
        }
        ensure!(
            stopping.elapsed() >= Duration::from_secs(8),
            "service dropped a live relay without waiting for its stop deadline"
        );
        wait_for(&host, ServiceState::Stopped).await?;
        ensure!(
            host.query_status()?.exit_code == windows_service::service::ServiceExitCode::Win32(0),
            "MotorHost stop reported failure"
        );
        ensure!(
            runner_pid()? == pid,
            "stopping MotorHost stopped or replaced MotorRunner"
        );
        host.start::<&str>(&[])?;
        wait_for(&host, ServiceState::Running).await?;
        // Wait for the normal authenticated admin status sample, not a local
        // bypass. The Run is never sent again, even if Attach initially refuses.
        let (mut resumed, attached) = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match admit(&f, attach, true).await {
                    Ok(session) => return session,
                    Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
                }
            }
        })
        .await
        .context("MotorHost did not admit replay after restart")?;
        ensure!(
            attached.purpose == Purpose::Attach && attached.jti == claims.jti,
            "Attach lease is for a different job"
        );
        write_frame(
            &mut resumed,
            &json!({"type":"attach", "job_id":claims.jti, "from_seq":cursor}),
        )
        .await?;
        expect_terminal(&mut resumed, &claims.jti, "motor-host-resumed-ok").await?;
        ensure!(
            runner_pid()? == pid,
            "MotorRunner process changed during host restart"
        );
        Ok(())
    })
    .await
    .context("Windows stop/restart test timed out")?
}
