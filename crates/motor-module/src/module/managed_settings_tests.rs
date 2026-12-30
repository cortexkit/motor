use super::*;
use crate::local_files::test_support::write_private;
use std::time::Duration;
use subc_client_rs::config::{ConfigGetReply, ConfigStatus};
use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::{authenticate_server, read_frame, write_frame, ConnectionInfo, Endpoint};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};

mod storage;

const DEADLINE: Duration = Duration::from_secs(8);

struct Daemon {
    handler: Handler,
    wire: TcpStream,
    serve: JoinHandle<Result<(), subc_client_rs::SubcModuleError>>,
    scratch: cortexkit_test_support::ScratchDir,
    handle: Option<ModuleHandle>,
}

impl Daemon {
    async fn start(gate: bool) -> Self {
        Self::start_with(gate, Handler::new).await
    }

    async fn start_with(gate: bool, handler: impl FnOnce(Config) -> Handler) -> Self {
        let mut daemon = Self::start_mode(gate, true, handler).await;
        daemon.install_handle();
        daemon
    }

    async fn start_mode(
        gate: bool,
        managed: bool,
        handler: impl FnOnce(Config) -> Handler,
    ) -> Self {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-managed-settings");
        let path = scratch.join("connection.json");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let connection = ConnectionInfo {
            schema: subc_transport::SCHEMA_VERSION,
            wire_version: None,
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            }],
            key: subc_transport::generate_key().unwrap(),
            daemon_id: subc_transport::generate_daemon_id().unwrap(),
            pid: std::process::id(),
            daemon_ver: "motor-test".into(),
        };
        write_private(&path, &serde_json::to_vec(&connection).unwrap());
        let config = Config {
            worktree_roots: vec![scratch.join("worktrees")],
            runner_instance: "test-settings".into(),
            broker_token_source: crate::BrokerTokenSource::Fake,
            broker_url: Some("http://127.0.0.1:1".into()),
            ..Default::default()
        };
        let mut handler = handler(config).with_module_id("motor");
        if managed {
            handler = handler
                .with_managed_settings(scratch.join("cortexkit/motor.jsonc"))
                .unwrap();
        }
        let serving = handler.clone();
        let register = tokio::spawn(async move {
            subc_client_rs::serve_with_handle(&path, manifest("motor"), serving)
                .await
                .unwrap()
        });
        let (mut wire, _) = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
        authenticate_server(
            &mut wire,
            &connection.key,
            &connection.daemon_id,
            &connection.daemon_ver,
            DEADLINE,
        )
        .await
        .unwrap();
        let hello = timeout(DEADLINE, read_frame(&mut wire))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(hello.header.ty, FrameType::Hello);
        let body: Value = serde_json::from_slice(&hello.body).unwrap();
        assert_eq!(body["manifest"]["ready"], false);
        subc_protocol::manifest::validate_hello_provider_declarations(&body).unwrap();
        assert!(body["manifest"]["provider_declarations"]["claustrum"].is_object());
        assert!(!body.to_string().contains(NETWORK_CAPABILITY));
        if managed {
            assert!(handler
                .health()
                .await
                .detail
                .unwrap()
                .contains("waiting for settings from the CortexKit service"));
        }
        std::fs::create_dir_all(scratch.join("cortexkit/motor")).unwrap();
        let descriptor = StorageDescriptor {
            module_id: "motor".into(),
            storage_namespace: "motor".into(),
            isolation: cortexkit_store_types::Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: scratch
                    .join("cortexkit/motor/store.db")
                    .to_str()
                    .unwrap()
                    .into(),
            },
        };
        let ack = ModuleHelloAckBody {
            resume_token: None,
            negotiated_ver: subc_protocol::PROTOCOL_VERSION,
            subc_ops: vec!["catalog.update".into()],
            subc_capabilities: if gate {
                vec!["config.gate".into()]
            } else {
                vec![]
            },
            storage: Some(serde_json::to_value(descriptor).unwrap()),
            machine_id: None,
        };
        send(
            &mut wire,
            FrameType::HelloAck,
            hello.header.corr,
            json!(ack),
        )
        .await;
        let (handle, serve) = timeout(DEADLINE, register).await.unwrap().unwrap();
        Self {
            handler,
            wire,
            serve: tokio::spawn(serve),
            scratch,
            handle: Some(handle),
        }
    }

    fn install_handle(&mut self) {
        self.handler.set_module_handle(self.handle.take().unwrap());
    }

    async fn request(&mut self, op: &str) -> (u64, Value) {
        let frame = self.next().await;
        assert_eq!(frame.header.ty, FrameType::Request);
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(body["op"], op, "{body}");
        (frame.header.corr, body)
    }

    async fn next(&mut self) -> Frame {
        timeout(DEADLINE, read_frame(&mut self.wire))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    async fn reply(&mut self, corr: u64, body: Value) {
        send(&mut self.wire, FrameType::Response, corr, body).await;
    }

    async fn deliver(&mut self, effective: Value, generation: u64) {
        let (corr, _) = self.request("config.get").await;
        let mut view = ConfigView::new(
            generation,
            effective,
            Default::default(),
            vec![],
            if generation == 0 {
                ConfigStatus::Unstamped
            } else {
                ConfigStatus::Pending
            },
        );
        let reply = if generation == 0 {
            ConfigGetReply::new(Some(view), None)
        } else {
            view.attempt = Some(generation + 100);
            ConfigGetReply::new(None, Some(view))
        };
        self.reply(corr, json!(reply)).await;
    }

    async fn bind(&mut self, bind: Value) {
        send(&mut self.wire, FrameType::Request, 800, bind).await;
        let reply = timeout(DEADLINE, read_frame(&mut self.wire))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(reply.header.ty, FrameType::Response);
    }

    async fn changed(&mut self, generation: u64) {
        send(
            &mut self.wire,
            FrameType::Push,
            0,
            json!({"op":"config.changed","generation":generation,"fields":[]}),
        )
        .await;
    }

    async fn finish(mut self) {
        write_frame(
            &mut self.wire,
            &Frame::build(
                FrameType::Goodbye,
                Flags::new(false, Priority::Passive, false),
                0,
                0,
                0,
                vec![],
            )
            .unwrap(),
        )
        .await
        .unwrap();
        drop(self.wire);
        timeout(DEADLINE, self.serve)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn send(wire: &mut TcpStream, ty: FrameType, corr: u64, body: Value) {
    send_on(wire, ty, 0, corr, body).await;
}

async fn send_on(wire: &mut TcpStream, ty: FrameType, channel: u16, corr: u64, body: Value) {
    write_frame(
        wire,
        &Frame::build(
            ty,
            Flags::new(false, Priority::Passive, false),
            channel,
            u32::from(channel != 0),
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn eligibility_change_sends_one_catalog_update_with_the_applied_capabilities() {
    use crate::{
        health_cache::ACCOUNT_REFRESH_INTERVAL,
        hosted::{account::tests::FakeVault, check::tests::account_token, test_http::Http},
        hosted_salt::tests::FakeVault as SaltVault,
    };

    let reply_ready = Arc::new(tokio::sync::Semaphore::new(0));
    let http = Http::with_async_reply({
        let reply_ready = Arc::clone(&reply_ready);
        move |path, _| {
            let reply_ready = Arc::clone(&reply_ready);
            async move {
                assert_eq!(path, "/v1/tenant");
                reply_ready.acquire().await.unwrap().forget();
                (
                    200,
                    serde_json::to_vec(&json!({"tenant_id":"acct:account", "eligible":true}))
                        .unwrap(),
                )
            }
        }
    })
    .await;
    let vault = FakeVault::new(vec![
        Ok(account_token("account")),
        Ok(account_token("account")),
    ]);
    let mut daemon = Daemon::start_with(true, |mut config| {
        config.broker_url = Some(http.url.clone());
        Handler::new(config)
            .with_account_tokens(vault.client())
            .with_module_secrets(SaltVault::new(Some(vec![7; 32])))
    })
    .await;
    let (corr, _) = daemon.request("config.declare").await;
    daemon.reply(corr, json!({"op":"config.declare"})).await;
    daemon.deliver(json!({"memory_sizes":true}), 0).await;
    let (corr, settings) = daemon.request("catalog.update").await;
    daemon.reply(corr, json!({"op":"catalog.update"})).await;
    let (corr, ready) = daemon.request("catalog.update").await;
    assert_eq!(ready["ready"], true);
    daemon.reply(corr, json!({"op":"catalog.update"})).await;

    reply_ready.add_permits(1);
    let (corr, changed) = daemon.request("catalog.update").await;
    assert_eq!(changed["capabilities"], settings["capabilities"]);
    assert_eq!(changed["provides"], settings["provides"]);
    daemon.reply(corr, json!({"op":"catalog.update"})).await;
    let checked = || {
        let HandlerOutcome::Response(bytes) = daemon.handler.eligibility_reply().unwrap() else {
            panic!("expected a reply");
        };
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["eligible"], true);
        reply["checked_at_ms"].as_u64().unwrap()
    };
    let first = checked();
    // Let the wall-clock timestamp advance before expediting the next sample.
    while crate::storage::now_ms() <= first {
        tokio::task::yield_now().await;
    }
    tokio::time::pause();
    tokio::time::advance(ACCOUNT_REFRESH_INTERVAL).await;
    tokio::time::resume();
    reply_ready.add_permits(1);
    timeout(DEADLINE, async {
        while checked() == first {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(http.requests.lock().unwrap().len(), 2);
    assert!(
        timeout(Duration::from_millis(100), read_frame(&mut daemon.wire))
            .await
            .is_err(),
        "no duplicate update for a changed value, and no update for a repeated value"
    );
    daemon.finish().await;
}

#[tokio::test]
async fn applied_views_update_capabilities_and_invalid_views_keep_the_previous_settings() {
    let mut daemon = Daemon::start(true).await;
    let (corr, declaration) = daemon.request("config.declare").await;
    assert_eq!(
        declaration["schema"]["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(
        declaration["schema"]["properties"]
            .as_object()
            .unwrap()
            .len(),
        8
    );
    assert!(
        std::path::Path::new(declaration["user_file"].as_str().unwrap())
            .ends_with("cortexkit/motor.jsonc")
    );
    daemon.reply(corr, json!({"op":"config.declare"})).await;

    daemon.deliver(json!({"admit_direct_exec":true,"network_routing":false,"linux_jobs_online_by_default":false}), 0).await;
    let (corr, update) = daemon.request("catalog.update").await;
    let provides = update["capabilities"]["provides"].as_array().unwrap();
    assert!(provides.contains(&json!(MEMORY_CAPABILITY)));
    assert!(provides.contains(&json!(MACOS_CAPABILITY)));
    assert!(!provides.contains(&json!(NETWORK_CAPABILITY)));
    assert!(provides.contains(&json!("exec-remote-offline/v1")));
    daemon.reply(corr, json!({"op":"catalog.update"})).await;
    let (corr, ready) = daemon.request("catalog.update").await;
    assert_eq!(ready["ready"], true);
    daemon.reply(corr, json!({"op":"catalog.update"})).await;
    let initial = daemon.handler.current_config();
    assert!(initial.admit_direct_exec);
    assert!(!initial.linux_jobs_online_by_default);
    assert!(initial.cancel_other_checkout_requires_force);

    daemon.changed(1).await;
    daemon
        .deliver(
            json!({"network_routing":true,"worktree_roots":["relative/path"]}),
            1,
        )
        .await;
    let (corr, refusal) = daemon.request("config.applied").await;
    assert_eq!(refusal["result"], "nack");
    // The schema's absolute-path pattern refuses the entry before Config's own guard.
    assert!(
        refusal["reasons"][0]
            .as_str()
            .unwrap()
            .contains("worktree_roots"),
        "{refusal}"
    );
    daemon.reply(corr, json!({"op":"config.applied"})).await;
    let retained = daemon.handler.current_config();
    assert!(retained.admit_direct_exec && retained.memory_sizes && !retained.network_routing);

    daemon.changed(2).await;
    // Removing the two overrides must bring Linux jobs back online without a restart.
    daemon
        .deliver(
            json!({"cancel_other_checkout_requires_force":false,"memory_sizes":false}),
            2,
        )
        .await;
    let (corr, update) = daemon.request("catalog.update").await;
    let provides = update["capabilities"]["provides"].as_array().unwrap();
    assert!(provides.contains(&json!(NETWORK_CAPABILITY)));
    assert!(provides.contains(&json!("exec-remote-offline/v1")));
    assert!(!provides.contains(&json!(MEMORY_CAPABILITY)));
    assert!(provides.contains(&json!(WINDOWS_CAPABILITY)));
    daemon.reply(corr, json!({"op":"catalog.update"})).await;
    let (corr, applied) = daemon.request("config.applied").await;
    assert_eq!(applied["result"], "ack");
    daemon.reply(corr, json!({"op":"config.applied"})).await;
    let config = daemon.handler.current_config();
    assert!(config.network_routing && !config.admit_direct_exec);
    assert!(config.linux_jobs_online_by_default);
    assert!(!config.cancel_other_checkout_requires_force);
    let health = daemon.handler.health().await.metrics.unwrap();
    assert_eq!(health["settings"]["pending_restart"], json!([]));
    daemon.finish().await;
}

#[tokio::test]
async fn first_settings_are_asked_for_again_after_a_failed_answer() {
    let mut daemon = Daemon::start(true).await;
    let (corr, _) = daemon.request("config.declare").await;
    // The client library retries a timeout. It must not also start our retry.
    daemon.handler.on_config_error(ConfigError::Timeout).await;
    let attempts = &daemon.handler.managed.as_ref().unwrap().asked_again;
    assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 0);
    daemon.reply(corr, json!({"op":"config.declare"})).await;
    for op in ["config.get", "catalog.update"] {
        if op == "catalog.update" {
            daemon.deliver(json!({}), 0).await;
        }
        let (corr, _) = daemon.request(op).await;
        let refusal = json!({"code":"internal_error", "message":"the daemon is still starting"});
        send(&mut daemon.wire, FrameType::Error, corr, refusal).await;
    }
    // Nobody announces a change of settings here.
    daemon.deliver(json!({"admit_direct_exec":true}), 0).await;
    for _ in ["capabilities", "readiness"] {
        let (corr, _) = daemon.request("catalog.update").await;
        daemon.reply(corr, json!({"op":"catalog.update"})).await;
    }
    assert!(daemon.handler.current_config().admit_direct_exec);
    // Applied settings are asked for only when the daemon announces a change.
    daemon.handler.ask_again_for_first_settings();
    assert!(
        timeout(Duration::from_millis(1500), read_frame(&mut daemon.wire))
            .await
            .is_err()
    );
    daemon.finish().await;
}

#[tokio::test]
async fn a_bound_terminal_route_is_told_which_setting_was_turned_off() {
    let mut daemon = Daemon::start(true).await;
    let (corr, _) = daemon.request("config.declare").await;
    daemon.reply(corr, json!({"op":"config.declare"})).await;
    daemon.deliver(json!({"admit_direct_exec":true}), 0).await;
    for _ in ["capabilities", "readiness"] {
        let (corr, _) = daemon.request("catalog.update").await;
        daemon.reply(corr, json!({"op":"catalog.update"})).await;
    }
    daemon
        .bind(json!({
            "op":"route.bind", "route_channel":7, "epoch":1,
            "target":{"kind":"management_surface", "module_id":"motor"},
            "identity":{"harness":"ck-motor-run", "session":"s"},
            "principal":{"kind":"direct"}, "scope":null
        }))
        .await;

    daemon.changed(1).await;
    daemon.deliver(json!({}), 1).await;
    let (corr, applied) = daemon.request("config.applied").await;
    assert_eq!(applied["result"], "ack");
    daemon.reply(corr, json!({"op":"config.applied"})).await;

    send_on(
        &mut daemon.wire,
        FrameType::Request,
        7,
        900,
        json!({"op":"exec.run", "params":{}}),
    )
    .await;
    let refused = timeout(DEADLINE, read_frame(&mut daemon.wire))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(refused.header.ty, FrameType::Error);
    let refused: Value = serde_json::from_slice(&refused.body).unwrap();
    assert_eq!(refused["code"], "motor_route_not_admitted");
    let message = refused["message"].as_str().unwrap();
    assert!(
        message.starts_with("motor requires an admitted reserved:aft or reserved:prefrontal route")
            && message.contains("set `admit_direct_exec` to `true`"),
        "{message}"
    );
    daemon.finish().await;
}

#[tokio::test]
async fn daemon_without_config_gate_stays_not_ready() {
    let daemon = Daemon::start(false).await;
    timeout(DEADLINE, async {
        loop {
            if daemon
                .handler
                .health()
                .await
                .detail
                .unwrap()
                .contains("the CortexKit service is too old for managed settings")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(daemon.handler.motor.get().is_none());
    let answer = daemon.handler.health_answer().await;
    let wire = serde_json::to_value(&answer).unwrap();
    assert_eq!(
        wire["causes"],
        json!([{"code":"module_not_ready", "group":"wait"}])
    );
    assert_eq!(wire["metrics"]["settings"]["applied"], false);
    assert_eq!(answer.report().status, HealthStatus::Failing);
    daemon.finish().await;
}
