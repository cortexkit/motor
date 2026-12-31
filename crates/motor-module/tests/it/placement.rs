use crate::{module::Handler, Config};
use cortexkit_test_support::ScratchDir;
use motor_protocol::{RunRequest, Uuid};
use serde_json::{json, Value};
use std::{fs, sync::Arc, time::Duration};
use subc_protocol::{Flags, Frame, FrameType, ModuleHelloAckBody, Priority, PROTOCOL_VERSION};
use subc_transport::{authenticate_server, read_frame, write_frame};
use tokio::{io::AsyncWriteExt, net::TcpStream, task::JoinHandle};

struct Rig {
    handler: Handler,
    daemon: TcpStream,
    serving: JoinHandle<Result<(), subc_client_rs::SubcModuleError>>,
    scratch: ScratchDir,
    root: std::path::PathBuf,
}

impl Rig {
    async fn new() -> Self {
        Self::with_module_id("ck-motor").await
    }

    async fn with_module_id(module_id: &str) -> Self {
        let handler = Handler::new(Config::default()).with_module_id(module_id);
        let rig = Self::start(handler, module_id).await;
        // Tests built on this rig read storage-backed health straight away,
        // so wait until the background storage open has finished.
        tokio::time::timeout(REPLY_LIMIT, rig.handler.storage_opened())
            .await
            .expect("module storage opens")
            .unwrap();
        rig
    }
    /// Serves `handler` against a fake daemon and sends it HELLO_ACK, without
    /// waiting for anything the handler does after that.
    async fn start(handler: Handler, module_id: &str) -> Self {
        let scratch = ScratchDir::new("mp");
        let path = scratch.join("connection.json");
        let root = scratch.join("s.ck-motor");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let connection = subc_transport::ConnectionInfo {
            schema: subc_transport::SCHEMA_VERSION,
            wire_version: None,
            endpoints: vec![subc_transport::Endpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            }],
            key: subc_transport::generate_key().unwrap(),
            daemon_id: subc_transport::generate_daemon_id().unwrap(),
            pid: std::process::id(),
            daemon_ver: "motor-test".into(),
        };
        // The shared test root may be group-writable, which write_atomic correctly
        // refuses because it can contain another user's replacement. This fixture
        // only needs an owner-only file for its reader; it does not test publication.
        let bytes = serde_json::to_vec_pretty(&connection).unwrap();
        crate::local_files::test_support::write_private(&path, &bytes);
        let h = handler.clone();
        let module_id = module_id.to_owned();
        let manifest_module_id = module_id.clone();
        // The SDK starts reading frames only once the boot half, which runs
        // `on_hello_ack`, has returned. Running both halves in one task lets a
        // test send frames before that and see whether they are answered.
        let serving = tokio::spawn(async move {
            let (handle, serving) = subc_client_rs::serve_with_handle(
                &path,
                crate::module::manifest_with_config(&manifest_module_id, &Config::default()),
                h.clone(),
            )
            .await?;
            h.set_module_handle(handle);
            serving.await
        });
        let (mut daemon, _) = listener.accept().await.unwrap();
        authenticate_server(
            &mut daemon,
            &connection.key,
            &connection.daemon_id,
            &connection.daemon_ver,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let hello = read_frame(&mut daemon).await.unwrap().unwrap();
        assert_eq!(hello.header.ty, FrameType::Hello);
        let descriptor = cortexkit_store_types::StorageDescriptor {
            module_id: module_id.clone(),
            storage_namespace: module_id,
            isolation: cortexkit_store_types::Isolation::Module,
            backend: cortexkit_store_types::StorageBackend::Sqlite {
                path: scratch.join("s").to_string_lossy().into_owned(),
            },
        };
        let ack = ModuleHelloAckBody {
            resume_token: None,
            negotiated_ver: PROTOCOL_VERSION,
            subc_ops: Vec::new(),
            subc_capabilities: Vec::new(),
            storage: Some(serde_json::to_value(descriptor).unwrap()),
            machine_id: None,
        };
        send(
            &mut daemon,
            FrameType::HelloAck,
            0,
            1,
            serde_json::to_value(ack).unwrap(),
        )
        .await;
        Self {
            handler,
            daemon,
            serving,
            scratch,
            root,
        }
    }
    async fn bind(&mut self, principal: Value, scope: Value) -> Frame {
        self.bind_target(
            principal,
            scope,
            json!({"kind":"management_surface", "module_id":"ck-motor"}),
        )
        .await
    }
    async fn bind_target(&mut self, principal: Value, scope: Value, target: Value) -> Frame {
        send(
            &mut self.daemon,
            FrameType::Request,
            0,
            2,
            json!({
                "op":"route.bind", "route_channel":7, "epoch":1,
                "target":target,
                // A self-asserted harness name must never authorize a direct caller.
                "identity":{"project_root":"/repo", "harness":"aft", "session":"session-42"},
                "principal":principal, "scope":scope
            }),
        )
        .await;
        receive(&mut self.daemon).await
    }
    async fn run(&mut self, preset: &str) -> Value {
        let request = RunRequest::new(
            "/not-a-worktree",
            "/not-a-repository",
            "/not-a-cwd",
            "echo forbidden",
        );
        send(
            &mut self.daemon,
            FrameType::Request,
            7,
            3,
            json!({"op":"exec.run", "params":request, "preset":preset}),
        )
        .await;
        let record = receive(&mut self.daemon).await;
        assert_eq!(record.header.ty, FrameType::StreamData);
        assert_eq!(
            receive(&mut self.daemon).await.header.ty,
            FrameType::StreamEnd
        );
        serde_json::from_slice(&record.body).unwrap()
    }
    async fn request(&mut self, op: &str, params: Value) -> Frame {
        send(
            &mut self.daemon,
            FrameType::Request,
            7,
            3,
            json!({"op":op, "params":params}),
        )
        .await;
        receive(&mut self.daemon).await
    }
    async fn stop(mut self) {
        send(&mut self.daemon, FrameType::Goodbye, 0, 0, Value::Null).await;
        tokio::time::timeout(REPLY_LIMIT, &mut self.serving)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        self.serving.abort();
    }
}
async fn send(daemon: &mut TcpStream, ty: FrameType, channel: u16, corr: u64, body: Value) {
    let frame = Frame::build(
        ty,
        Flags::new(false, Priority::Passive, false),
        channel,
        if channel == 0 { 0 } else { 1 },
        corr,
        if matches!(ty, FrameType::Goodbye | FrameType::Cancel) {
            Vec::new()
        } else {
            serde_json::to_vec(&body).unwrap()
        },
    )
    .unwrap();
    write_frame(daemon, &frame).await.unwrap();
    daemon.flush().await.unwrap();
}
/// Only ends a test that hangs. How soon a reply comes is not checked with it: the
/// runs behind these replies start Git and a runner, which can take many seconds
/// on a busy machine.
const REPLY_LIMIT: Duration = Duration::from_secs(60);
async fn receive(daemon: &mut TcpStream) -> Frame {
    tokio::time::timeout(REPLY_LIMIT, read_frame(daemon))
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}
fn aft() -> Value {
    json!({"kind":"reserved", "module_id":"aft"})
}
fn core() -> Value {
    json!({"kind":"reserved", "module_id":"prefrontal"})
}
/// The core's retired id, refused like any other module.
fn retired_core() -> Value {
    json!({"kind":"reserved", "module_id":"prefrontal-core"})
}

#[tokio::test]
async fn aft_bind_is_admitted() {
    let mut rig = Rig::new().await;
    assert_eq!(
        rig.bind(aft(), Value::Null).await.header.ty,
        FrameType::Response
    );
    rig.stop().await;
}

#[tokio::test]
async fn unknown_call_mode_is_refused_without_breaking_known_binds() {
    let mut rig = Rig::new().await;
    send(
        &mut rig.daemon,
        FrameType::Request,
        0,
        2,
        json!({
            "op":"route.bind", "route_channel":7, "epoch":1,
            "target":{"kind":"management_surface", "module_id":"ck-motor"},
            "identity":{"project_root":"/repo", "harness":"aft", "session":"session-42"},
            "principal":aft(), "call_mode":"future_mode"
        }),
    )
    .await;
    let refusal = receive(&mut rig.daemon).await;
    assert_eq!(refusal.header.ty, FrameType::Error);
    let error: Value = serde_json::from_slice(&refusal.body).unwrap();
    assert_eq!(error["code"], "motor_call_mode_unsupported", "{error}");
    assert_eq!(
        rig.bind(aft(), Value::Null).await.header.ty,
        FrameType::Response
    );
    rig.stop().await;
}

#[tokio::test]
async fn direct_bind_is_refused_by_name_even_when_harness_claims_aft() {
    let mut rig = Rig::new().await;
    let reply = rig.bind(json!({"kind":"direct"}), Value::Null).await;
    assert_eq!(reply.header.ty, FrameType::Error);
    let error: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error["code"], "motor_direct_refused");
    assert!(error["message"].as_str().unwrap().contains("direct"));
    rig.stop().await;
}

async fn bind_stamped_app(rig: &mut Rig, app: &str) -> Frame {
    send(
        &mut rig.daemon,
        FrameType::Request,
        0,
        2,
        json!({
            "op":"route.bind", "route_channel":7, "epoch":1,
            "target":{"kind":"management_surface", "module_id":"ck-motor"},
            "identity":{"project_root":"/repo", "harness":"aft", "session":"session-42"},
            "principal":{"kind":"direct"},
            "operator_app":{"app":app,"pid":42},
        }),
    )
    .await;
    receive(&mut rig.daemon).await
}

#[tokio::test]
async fn stamped_desktop_direct_route_only_reads_eligibility_when_direct_exec_is_off() {
    let mut rig = Rig::new().await;
    assert_eq!(
        bind_stamped_app(&mut rig, "alfonso-desktop")
            .await
            .header
            .ty,
        FrameType::Response
    );
    let response = rig.request("remote_builds.eligibility", json!({})).await;
    assert_eq!(response.header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&response.body).unwrap();
    assert!(reply.get("eligible").unwrap().is_null());
    assert!(reply.get("account_ref").unwrap().is_null());
    assert_eq!(
        reply["valid_until_ms"].as_u64().unwrap() - reply["checked_at_ms"].as_u64().unwrap(),
        660_000
    );

    for op in [
        "exec.run",
        "exec.status",
        "hosted.check",
        "hosted.first",
        "hosted.list",
        "hosted.cancel_any",
        "unknown",
    ] {
        let response = rig.request(op, json!({})).await;
        assert_eq!(response.header.ty, FrameType::Error, "{op}");
        let error: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(error["code"], "motor_direct_refused", "{op}");
    }
    rig.stop().await;
}

#[tokio::test]
async fn another_operator_app_stamp_does_not_admit_a_direct_route() {
    let mut rig = Rig::new().await;
    let response = bind_stamped_app(&mut rig, "other-app").await;
    assert_eq!(response.header.ty, FrameType::Error);
    let error: Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(error["code"], "motor_direct_refused");
    rig.stop().await;
}

#[tokio::test]
async fn reserved_aft_can_read_eligibility_but_reserved_core_cannot() {
    for (principal, expected) in [(aft(), FrameType::Response), (core(), FrameType::Error)] {
        let mut rig = Rig::new().await;
        assert_eq!(
            rig.bind(principal, Value::Null).await.header.ty,
            FrameType::Response
        );
        assert_eq!(
            rig.request("remote_builds.eligibility", json!({}))
                .await
                .header
                .ty,
            expected
        );
        rig.stop().await;
    }
}

#[tokio::test]
async fn unverified_and_absent_principals_are_refused() {
    for principal in [json!({"kind":"unverified"}), Value::Null] {
        let mut rig = Rig::new().await;
        let reply = rig.bind(principal, Value::Null).await;
        assert_eq!(reply.header.ty, FrameType::Error);
        let error: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(error["code"], "motor_unverified_refused");
        rig.stop().await;
    }
}
#[tokio::test]
async fn retired_core_id_is_refused_at_bind() {
    let mut rig = Rig::new().await;
    let reply = rig.bind(retired_core(), Value::Null).await;
    assert_ne!(reply.header.ty, FrameType::Response);
    let error: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error["code"], "motor_principal_refused");
    rig.stop().await;
}
#[tokio::test]
async fn core_is_refused_exec_run() {
    let mut rig = Rig::with_module_id("motor").await;
    assert_eq!(
        rig.bind(core(), Value::Null).await.header.ty,
        FrameType::Response
    );
    let request = RunRequest::new(
        "/not-a-worktree",
        "/not-a-repository",
        "/not-a-cwd",
        "echo forbidden",
    );
    let reply = rig
        .request("exec.run", serde_json::to_value(request).unwrap())
        .await;
    assert_op_refused(&reply, "motor", "prefrontal", "exec.run");
    let stored = crate::storage::durable_value(&rig.root).unwrap();
    assert_eq!(
        stored["jobs"],
        json!({}),
        "authorization must precede job creation"
    );
    assert_eq!(
        stored["_journal"]["seq"], 0,
        "initializing an empty checkpoint must not admit a mutation"
    );
    rig.stop().await;
}
#[tokio::test]
async fn exec_status_empty_params_preserves_aggregate_reply_bytes() {
    let mut rig = Rig::new().await;
    assert_eq!(
        rig.bind(aft(), Value::Null).await.header.ty,
        FrameType::Response
    );
    let reply = rig.request("exec.status", json!({})).await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(reply.body, br#"{"queue_depth":0,"running_jobs":[],"server_reachable":false,"repositories":[],"rustc_version":"hosted"}"#);
    let disk = rig.request("exec.status", json!({"disk":true})).await;
    assert_eq!(disk.header.ty, FrameType::Response);
    // The hosted aggregate has no runner disk observation, so opting in
    // does not change the empty-params reply.
    assert_eq!(disk.body, reply.body);
    rig.stop().await;
}
fn assert_op_refused(reply: &Frame, self_module_id: &str, principal: &str, op: &str) {
    assert_eq!(reply.header.ty, FrameType::Error);
    let error: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error["code"], "motor_op_not_permitted_for_principal");
    let message = error["message"].as_str().unwrap();
    assert!(message.starts_with(&format!("{self_module_id} refuses {op}")));
    assert!(message.contains(&format!("reserved:{principal}")));
    assert!(message.contains(op));
}
/// The daemon's stamp on a route that Basal opens for a flow.
fn flow_scope(flow_id: &str, owner: &str, owner_authorized: bool) -> Value {
    json!({"owner":{"kind":"reserved", "module_id":owner}, "ref":"flow-scope-1", "scope_epoch":1, "kind":"head", "attributes":{"flow_id":flow_id}, "owner_authorized":owner_authorized})
}
fn basal() -> Value {
    json!({"kind":"reserved", "module_id":"basal"})
}

#[tokio::test]
async fn remaining_cross_principal_and_unknown_operations_are_refused_before_params() {
    for (principal, scope, ops) in [
        (
            "prefrontal",
            Value::Null,
            vec![
                "exec.attach",
                "exec.cancel",
                "exec.status",
                "workspace.prepare",
                "workspace.drop",
                "unknown",
            ],
        ),
        (
            "aft",
            Value::Null,
            vec!["workspace.prepare", "workspace.drop", "unknown"],
        ),
    ] {
        let mut rig = Rig::with_module_id("motor").await;
        assert_eq!(
            rig.bind(json!({"kind":"reserved", "module_id":principal}), scope)
                .await
                .header
                .ty,
            FrameType::Response
        );
        for op in ops {
            let reply = rig.request(op, Value::Null).await;
            assert_op_refused(&reply, "motor", principal, op);
        }
        rig.stop().await;
    }
}
#[tokio::test]
async fn removed_runner_health_is_refused_like_an_unknown_operation() {
    let mut rig = Rig::new().await;
    assert_eq!(
        rig.bind(aft(), Value::Null).await.header.ty,
        FrameType::Response
    );
    for op in ["runner.health", "unknown"] {
        let reply = rig.request(op, Value::Null).await;
        assert_op_refused(&reply, "ck-motor", "aft", op);
    }
    rig.stop().await;
}
/// After a restart many callers reattach at once. The SDK reads no frame, route
/// binds included, until `on_hello_ack` returns, so that hook must not wait for
/// the storage open: binds are answered while storage is still opening, and a
/// request that needs storage waits for it.
#[tokio::test]
async fn binds_are_answered_while_storage_opens_and_requests_wait_for_it() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let handler = Handler::new(Config::default()).with_storage_gate(Arc::clone(&gate));
    let mut rig = Rig::start(handler, "ck-motor").await;
    assert_eq!(
        rig.bind(aft(), Value::Null).await.header.ty,
        FrameType::Response
    );
    assert!(
        rig.handler.initialized().is_err(),
        "the bind must be answered before storage has opened"
    );
    send(
        &mut rig.daemon,
        FrameType::Request,
        7,
        3,
        json!({"op":"exec.status", "params":{}}),
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), read_frame(&mut rig.daemon))
            .await
            .is_err(),
        "a request that needs storage must wait while it opens"
    );
    gate.add_permits(1);
    let reply = receive(&mut rig.daemon).await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(reply.body, br#"{"queue_depth":0,"running_jobs":[],"server_reachable":false,"repositories":[],"rustc_version":"hosted"}"#);
    rig.stop().await;
}
/// A request is refused with the typed, retryable `motor_unavailable` once it
/// has waited the storage deadline.
#[tokio::test]
async fn a_request_is_refused_as_unavailable_when_storage_misses_the_deadline() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let deadline = Duration::from_millis(200);
    let handler = Handler::new(Config::default())
        .with_storage_gate(Arc::clone(&gate))
        .with_storage_ready_deadline(deadline);
    let mut rig = Rig::start(handler, "ck-motor").await;
    assert_eq!(
        rig.bind(aft(), Value::Null).await.header.ty,
        FrameType::Response
    );
    let started = std::time::Instant::now();
    let reply = rig.request("exec.status", json!({})).await;
    assert!(started.elapsed() >= deadline, "refused before the deadline");
    assert_eq!(reply.header.ty, FrameType::Error);
    let error: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error["code"], "motor_unavailable");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .starts_with("ck-motor unavailable: storage still opening after 200 ms"),
        "{error}"
    );
    rig.stop().await;
}
#[tokio::test]
async fn basal_routes_including_the_retired_health_flow_are_refused_at_bind() {
    // Basal itself, another flow, a stamp core wasn't authorized to set, and a
    // stamp owned by another module all carry the basal principal.
    for scope in [
        Value::Null,
        flow_scope("some-other-flow", "prefrontal", true),
        flow_scope("motor-build-server-health", "prefrontal", true),
        flow_scope("motor-build-server-health", "prefrontal", false),
        flow_scope("motor-build-server-health", "basal", true),
    ] {
        let mut rig = Rig::with_module_id("motor").await;
        let reply = rig.bind(basal(), scope.clone()).await;
        assert_eq!(reply.header.ty, FrameType::Error, "{scope}");
        let error: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(error["code"], "motor_principal_refused", "{scope}");
        assert!(error["message"]
            .as_str()
            .unwrap()
            .starts_with("motor refuses reserved:basal"));
        rig.stop().await;
    }
}
#[tokio::test]
async fn other_reserved_principals_are_refused_at_bind() {
    let mut rig = Rig::with_module_id("motor").await;
    let reply = rig
        .bind(
            json!({"kind":"reserved", "module_id":"claustrum"}),
            Value::Null,
        )
        .await;
    assert_eq!(reply.header.ty, FrameType::Error);
    let error: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error["code"], "motor_principal_refused");
    assert!(error["message"]
        .as_str()
        .unwrap()
        .starts_with("motor refuses reserved:claustrum"));
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("reserved:claustrum"));
    rig.stop().await;
}

#[tokio::test]
async fn scoped_jobs_persist_session_preset_and_scope_without_preset_policy() {
    let mut rig = Rig::new().await;
    let scope = json!({"owner":{"kind":"reserved", "module_id":"prefrontal"}, "ref":"scope-42", "scope_epoch":9, "kind":"head", "attributes":{}, "owner_authorized":true});
    assert_eq!(rig.bind(aft(), scope).await.header.ty, FrameType::Response);
    for preset in ["mason", "unknown-to-motor"] {
        let terminal = rig.run(preset).await;
        let state = crate::storage::durable_value(&rig.root).unwrap();
        let id = terminal["job_id"].as_str().unwrap();
        assert_eq!(
            state["jobs"][id]["attribution"],
            json!({"session":"session-42", "preset":preset, "scope_ref":"scope-42", "scope_epoch":9})
        );
    }
    let descriptor_store = rig.scratch.join("s");
    assert!(
        !descriptor_store.exists(),
        "motor uses the descriptor as a JSON sidecar location, not SQLite"
    );
    rig.stop().await;
}
#[test]
fn older_state_loads_without_attribution_and_keeps_cancel_intent() {
    let scratch = ScratchDir::new("motor-old-state");
    let id = Uuid::now_v7();
    fs::write(scratch.join("state.json"), serde_json::to_vec(&json!({"jobs":{id.to_string():{"queue_wait_limit_s":17,"pending_cancel":true,"local_terminal":null}}, "snapshots":{}})).unwrap()).unwrap();
    let store = crate::storage::Storage::open(scratch.path()).unwrap();
    let job = store.job(id).unwrap();
    assert_eq!(job.queue_wait_limit_s, 17);
    assert!(job.pending_cancel);
    assert_eq!(job.attribution, None);
}
// Needs the runner of `recovery`.
#[cfg(unix)]
mod request_pools {
    use super::super::recovery::{collect, terminal, Cut, Fixture};
    use super::*;
    use motor_protocol::{Outcome, StreamRecord};
    use std::collections::HashMap;
    use subc_client_rs::ModuleHandler;

    fn pool_request(f: &Fixture) -> RunRequest {
        let mut request = f.request("echo pool-ready; sleep 600");
        request.weight_hint = Some(1);
        request
    }

    // The run captures two real Git repositories before connecting. Check
    // which pool holds the request at that boundary, then start the reply
    // watchdog. Otherwise it measures Git and disk contention on the host.
    async fn release_captured_run(f: &Fixture, rig: &Rig, pool: &str) {
        f.proxy.cut_seen.notified().await;
        let metrics = rig.handler.health().await.metrics.unwrap();
        assert!(metrics["request_pools"][pool]["in_use"].as_u64().unwrap() > 0);
        f.proxy.connect_release.notify_one();
    }

    fn aft_body(method: &str, params: impl serde::Serialize) -> Vec<u8> {
        serde_json::to_vec(&json!({"method":method, "params":params})).unwrap()
    }

    async fn send_body(daemon: &mut TcpStream, corr: u64, body: Vec<u8>) {
        let frame = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Passive, false),
            7,
            1,
            corr,
            body,
        )
        .unwrap();
        write_frame(daemon, &frame).await.unwrap();
        daemon.flush().await.unwrap();
    }

    async fn reply_on(rig: &mut Rig, corr: u64) -> Frame {
        tokio::time::timeout(REPLY_LIMIT, async {
            loop {
                let frame = read_frame(&mut rig.daemon).await.unwrap().unwrap();
                if frame.header.corr == corr {
                    return frame;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("request {corr} did not answer within {REPLY_LIMIT:?}"))
    }

    #[tokio::test]
    async fn keyed_aft_resubmits_keep_both_streams_in_long_held_pool() {
        let f = Fixture::new(Cut::HoldConnect, 1).await;
        let motor = f.motor();
        let handler = Handler::new(f.config.clone()).with_motor(motor.clone());
        let mut rig = Rig::start(handler, "ck-motor").await;
        assert_eq!(
            rig.bind(aft(), Value::Null).await.header.ty,
            FrameType::Response
        );
        let mut request = pool_request(&f);
        request.submission_key = Some("pool:submission-0001".into());
        let body = aft_body("exec.run", &request);
        assert!(body.starts_with(br#"{"method":"exec.run","params":{"#));
        send_body(&mut rig.daemon, 100, body.clone()).await;
        send_body(&mut rig.daemon, 101, body).await;
        release_captured_run(&f, &rig, "long_held").await;
        let mut accepted = HashMap::new();
        while accepted.len() < 2 {
            let frame = receive(&mut rig.daemon).await;
            assert_eq!(frame.header.ty, FrameType::StreamData);
            if let StreamRecord::Accepted(record) = serde_json::from_slice(&frame.body).unwrap() {
                accepted.insert(frame.header.corr, record);
            }
        }
        let id = accepted[&100].job_id;
        assert_eq!(id, accepted[&101].job_id);
        assert_eq!(
            accepted.values().filter(|record| record.attached).count(),
            1
        );
        assert_eq!(
            f.proxy
                .frames
                .lock()
                .unwrap()
                .iter()
                .filter(|frame| matches!(frame, motor_protocol::Frame::Run(_)))
                .count(),
            1
        );
        let metrics = rig.handler.health().await.metrics.unwrap();
        assert_eq!(metrics["request_pools"]["long_held"]["in_use"], 2);
        assert_eq!(metrics["request_pools"]["default"]["in_use"], 0);
        assert_eq!(metrics["request_pools"]["long_held_fallbacks_total"], 0);
        motor
            .cancel(motor_protocol::CancelRequest::new(id))
            .await
            .unwrap();
        rig.stop().await;
    }

    #[tokio::test]
    async fn reordered_stream_envelopes_increment_health_counter_and_warn_once() {
        let logs = crate::logging::Captured::default();
        let _guard = crate::logging::scoped(logs.clone());
        let f = Fixture::new(Cut::HoldConnect, 1).await;
        let motor = f.motor();
        let handler = Handler::new(f.config.clone()).with_motor(motor.clone());
        let mut rig = Rig::start(handler, "ck-motor").await;
        assert_eq!(
            rig.bind(aft(), Value::Null).await.header.ty,
            FrameType::Response
        );
        // Deliberately put params before method, unlike AFT's compact envelope.
        let body = format!(
            r#"{{"params":{},"method":"exec.run"}}"#,
            serde_json::to_string(&pool_request(&f)).unwrap()
        )
        .into_bytes();
        send_body(&mut rig.daemon, 100, body).await;
        release_captured_run(&f, &rig, "default").await;
        let first = reply_on(&mut rig, 100).await;
        let StreamRecord::Accepted(accepted) = serde_json::from_slice(&first.body).unwrap() else {
            panic!("expected acceptance: {first:?}")
        };
        let id = accepted.job_id;
        let body =
            format!(r#"{{"params":{{"job_id":"{id}","from_seq":0}},"method":"exec.attach"}}"#)
                .into_bytes();
        send_body(&mut rig.daemon, 101, body).await;
        assert_eq!(
            reply_on(&mut rig, 101).await.header.ty,
            FrameType::StreamData
        );
        let metrics = rig.handler.health().await.metrics.unwrap();
        assert_eq!(metrics["request_pools"]["long_held_fallbacks_total"], 2);
        assert_eq!(metrics["request_pools"]["default"]["in_use"], 2);
        assert_eq!(metrics["request_pools"]["long_held"]["in_use"], 0);
        let text = logs.text();
        let warnings: Vec<_> = text
            .lines()
            .filter(|line| line.contains("long-held request used default pool"))
            .collect();
        assert_eq!(warnings.len(), 1, "{text}");
        assert!(
            warnings[0].contains("WARN")
                && warnings[0].contains("op=exec.run")
                && warnings[0].contains("first_key=\"params\""),
            "{text}"
        );
        assert!(!warnings[0].contains("echo pool-ready"));
        motor
            .cancel(motor_protocol::CancelRequest::new(id))
            .await
            .unwrap();
        rig.stop().await;
    }

    #[tokio::test]
    async fn eighty_run_streams_leave_status_cancel_and_attach_responsive() {
        async fn reply_on(rig: &mut Rig, corr: u64) -> Frame {
            loop {
                let frame = read_frame(&mut rig.daemon).await.unwrap().unwrap();
                if frame.header.corr == corr {
                    return frame;
                }
            }
        }

        async fn assert_streams_held(rig: &Rig, streams: u64) {
            let metrics = rig.handler.health().await.metrics.unwrap();
            assert_eq!(metrics["request_pools"]["long_held"]["in_use"], streams);
            assert_eq!(metrics["request_pools"]["long_held"]["waiting"], 0);
            assert_eq!(metrics["request_pools"]["default"]["waiting"], 0);
            // Only status and health can contribute shared slots here; once
            // sent, their reply tasks may still be releasing those slots.
            assert!(
                metrics["request_pools"]["default"]["in_use"]
                    .as_u64()
                    .unwrap()
                    <= 2
            );
        }

        let f = Fixture::with_runner_config(Cut::None, 1, None, |config| {
            config.max_queue_depth = 128;
        })
        .await;
        let motor = f.motor();
        let handler = Handler::new(f.config.clone()).with_motor(motor.clone());
        let mut rig = Rig::start(handler, "ck-motor").await;
        assert_eq!(
            rig.bind(aft(), Value::Null).await.header.ty,
            FrameType::Response
        );
        let mut runs = HashMap::new();
        let mut output_corr = None;
        // The running job cannot finish by itself, so the other jobs remain
        // queued and all 80 streams hold their slots until explicit cancellation.
        let mut request = f.request("echo pool-ready; while :; do sleep 600; done");
        request.weight_hint = Some(1);
        for corr in 100..180 {
            send_body(&mut rig.daemon, corr, aft_body("exec.run", &request)).await;
        }
        while runs.len() < 80 {
            let frame = read_frame(&mut rig.daemon).await.unwrap().unwrap();
            assert_eq!(
                frame.header.ty,
                FrameType::StreamData,
                "run ended before acceptance: {frame:?}"
            );
            let record: StreamRecord = serde_json::from_slice(&frame.body).unwrap();
            match record {
                StreamRecord::Accepted(accepted) => {
                    runs.insert(frame.header.corr, accepted.job_id);
                    // Check routing during admission, before a misplaced run
                    // could fill the shared pool and block the rest of the batch.
                    let metrics = rig.handler.health().await.metrics.unwrap();
                    assert_eq!(metrics["request_pools"]["default"]["in_use"], 0);
                    assert!(
                        metrics["request_pools"]["long_held"]["in_use"]
                            .as_u64()
                            .unwrap()
                            >= runs.len() as u64
                    );
                }
                StreamRecord::Terminal(terminal) => panic!("run refused: {terminal:?}"),
                StreamRecord::Output(_) => output_corr = Some(frame.header.corr),
                _ => {}
            }
        }
        assert_eq!(
            runs.values()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            80
        );

        // A queued attach has no output to replay yet. Pick the run that has
        // produced output, so attach responsiveness is observable on the wire.
        let output_corr = loop {
            if let Some(corr) = output_corr {
                break corr;
            }
            let frame = read_frame(&mut rig.daemon).await.unwrap().unwrap();
            if frame.header.ty == FrameType::StreamData
                && matches!(
                    serde_json::from_slice::<StreamRecord>(&frame.body).unwrap(),
                    StreamRecord::Output(_)
                )
            {
                output_corr = Some(frame.header.corr);
            }
        };
        let id = runs[&output_corr];

        // Pool occupancy, not elapsed time, proves the replies below arrive
        // before the blocked runs release their slots. The test runner supplies
        // the hang watchdog; no per-operation deadline measures machine speed.
        assert_streams_held(&rig, 80).await;
        send(
            &mut rig.daemon,
            FrameType::Request,
            7,
            200,
            json!({"op":"exec.status", "params":{}}),
        )
        .await;
        assert_eq!(reply_on(&mut rig, 200).await.header.ty, FrameType::Response);
        assert_streams_held(&rig, 80).await;
        let health = rig.handler.health().await.metrics.unwrap();
        assert_eq!(health["request_pools"]["long_held"]["in_use"], 80);
        assert_eq!(health["request_pools"]["long_held"]["limit"], 256);
        assert_eq!(health["request_pools"]["default"]["limit"], 64);
        assert_eq!(health["request_pools"]["long_held_fallbacks_total"], 0);
        assert_streams_held(&rig, 80).await;

        send_body(
            &mut rig.daemon,
            202,
            aft_body("exec.attach", json!({"job_id":id,"from_seq":0})),
        )
        .await;
        let attached = reply_on(&mut rig, 202).await;
        assert_eq!(
            attached.header.ty,
            FrameType::StreamData,
            "attach must answer while runs stay open"
        );
        let report = rig.handler.health().await;
        let metrics = report.metrics.unwrap();
        assert_eq!(metrics["request_pools"]["long_held"]["in_use"], 81);
        assert!(serde_json::to_vec(&metrics).unwrap().len() < 16 * 1024);
        assert_streams_held(&rig, 81).await;

        // A cancel of a job without a record says so with a code of its own, so the
        // caller stops asking.
        send(
            &mut rig.daemon,
            FrameType::Request,
            7,
            204,
            json!({"op":"exec.cancel", "params":{"job_id":uuid::Uuid::now_v7()}}),
        )
        .await;
        let unknown = reply_on(&mut rig, 204).await;
        assert_eq!(unknown.header.ty, FrameType::Error);
        let error: serde_json::Value = serde_json::from_slice(&unknown.body).unwrap();
        assert_eq!(error["code"], "motor_job_not_found");

        // Cancellation is the first operation allowed to release a run slot.
        send(
            &mut rig.daemon,
            FrameType::Request,
            7,
            203,
            json!({"op":"exec.cancel", "params":{"job_id":id}}),
        )
        .await;
        let cancelled = reply_on(&mut rig, 203).await;
        assert_eq!(cancelled.header.ty, FrameType::Response);
        let reply: motor_protocol::CancelReply = serde_json::from_slice(&cancelled.body).unwrap();
        assert_eq!(reply.job_id, id);
        let replay = collect(
            motor
                .attach(motor_protocol::AttachRequest::new(id, 0))
                .unwrap(),
        )
        .await;
        assert_eq!(terminal(&replay).job_id, id);
        assert_eq!(
            terminal(&replay).outcome,
            Outcome::Signal {
                signal: libc::SIGTERM
            }
        );
        for other in runs.values().filter(|other| **other != id) {
            assert!(!motor.pending(*other), "cancel must not target another job");
        }
        for id in runs.values() {
            motor
                .cancel(motor_protocol::CancelRequest::new(*id))
                .await
                .unwrap();
        }
        rig.stop().await;
    }

    #[tokio::test]
    async fn same_route_stream_cancel_and_immediate_followup_do_not_cancel_jobs() {
        for learn_id in [false, true] {
            let cut = if learn_id {
                Cut::HoldConnect
            } else {
                Cut::None
            };
            let f = Fixture::new(cut, 1).await;
            let motor = f.motor();
            let handler = Handler::new(f.config.clone()).with_motor(motor.clone());
            let mut rig = Rig::start(handler, "ck-motor").await;
            assert_eq!(
                rig.bind(aft(), Value::Null).await.header.ty,
                FrameType::Response
            );
            send_body(&mut rig.daemon, 100, aft_body("exec.run", pool_request(&f))).await;
            let id = if learn_id {
                release_captured_run(&f, &rig, "long_held").await;
                let frame = reply_on(&mut rig, 100).await;
                let StreamRecord::Accepted(accepted) = serde_json::from_slice(&frame.body).unwrap()
                else {
                    panic!("expected accepted record: {frame:?}")
                };
                Some(accepted.job_id)
            } else {
                None
            };
            // The agent tool (AFT) detaches the subscription, then keeps the
            // same route alive with attach (if it knows the id) or status
            // (before acceptance).
            send(&mut rig.daemon, FrameType::Cancel, 7, 100, Value::Null).await;
            let followup = match id {
                Some(id) => aft_body("exec.attach", json!({"job_id":id,"from_seq":0})),
                None => aft_body("exec.status", json!({})),
            };
            send_body(&mut rig.daemon, 101, followup).await;
            let mut detached = false;
            let mut answered = false;
            let mut skipped_handler = false;
            tokio::time::timeout(Duration::from_secs(30), async {
                while !detached || !answered {
                    let frame = read_frame(&mut rig.daemon).await.unwrap().unwrap();
                    if frame.header.corr == 100 {
                        if frame.header.ty == FrameType::Error {
                            let error: Value = serde_json::from_slice(&frame.body).unwrap();
                            assert_eq!(error["code"], "cancelled");
                            skipped_handler = true;
                        }
                        detached |= frame.header.ty == FrameType::StreamEnd
                            || frame.header.ty == FrameType::Error;
                    } else if frame.header.corr == 101 {
                        if id.is_some() {
                            assert_eq!(frame.header.ty, FrameType::StreamData);
                            match serde_json::from_slice(&frame.body).unwrap() {
                                StreamRecord::Started(_) => {}
                                StreamRecord::Output(output) => {
                                    assert!(output.bytes.0.starts_with(b"pool-ready"));
                                    answered = true;
                                }
                                other => panic!("attach must follow the detached job: {other:?}"),
                            }
                        } else {
                            assert_eq!(frame.header.ty, FrameType::Response);
                            answered = true;
                        }
                    }
                }
            })
            .await
            .expect("detach and its same-route follow-up must both settle");
            // A Cancel frame can reach the SDK before or after the run handler
            // starts. In either case detaching must not record a job cancellation.
            if !skipped_handler {
                let id = tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        let id = f.proxy.frames.lock().unwrap().iter().find_map(|frame| {
                            if let motor_protocol::Frame::Run(run) = frame {
                                Some(run.job_id)
                            } else {
                                None
                            }
                        });
                        if let Some(id) = id {
                            break id;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("detached run must still reach the runner");
                assert!(
                    !motor.pending(id),
                    "subscription Cancel is detach, not exec.cancel"
                );
                motor
                    .cancel(motor_protocol::CancelRequest::new(id))
                    .await
                    .unwrap();
            }
            rig.stop().await;
        }
    }
}
