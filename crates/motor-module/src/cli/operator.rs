//! What the commands that act on any build of this computer share: `ck motor
//! list`, `ck motor first` and `ck motor cancel --any`. They name no job
//! secret, so they skip the attach machinery of the other commands.

use super::{direct_envelope, SubcClient, SubmitError};
use crate::motor::builds;
use crate::storage::StoreDamage;
use std::time::Duration;
use subc_client_rs::{CallError, CallOptions};

/// The module may have to renew the account's sign-in and ask the broker a
/// second time, each step with its own 15-second limit.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Set to `1` by the agent's shell tool in the shells of its workers. A worker
/// doesn't know what else waits or who needs it, so whoever gave it the work
/// decides. This prevents mistakes, not misuse: anyone can unset it.
const WORKER_SHELL: &str = "AFT_GH_SHIM_WORKER";

fn is_worker_shell() -> bool {
    std::env::var_os(WORKER_SHELL).is_some_and(|value| value == "1")
}

/// Added to what `ck motor cancel` says when it can't use the caller's secret
/// or arguments. Empty in a worker's shell, which may not use `--any`.
pub(super) fn any_hint() -> &'static str {
    if is_worker_shell() {
        ""
    } else {
        "; to end a build that another program on this computer started, use --any"
    }
}

/// In a worker's shell, says whom to ask to do `what` with `command`.
pub(super) fn refuses_worker(name: &str, what: &str, command: &str) -> bool {
    let worker = is_worker_shell();
    if worker {
        eprintln!("ck motor {name}: ask the Fonso you work for to {what} ({command})");
    }
    worker
}

fn failure(error: &CallError, what: &str) -> String {
    match error {
        CallError::Module(body) if body.code == "motor_op_not_permitted_for_principal" => {
            format!("the running ck-motor is too old to {what}")
        }
        CallError::Module(body) => body.message.clone(),
        _ => format!("ck-motor gave no answer: {error}"),
    }
}

/// Why no route opened. ck-motor's own refusal, for example because terminal
/// commands are turned off, says what to do, so it stands alone.
fn route_failure(error: CallError) -> SubmitError {
    match error.route_open_refusal() {
        Some(refusal)
            if refusal.code.starts_with("motor_")
                || StoreDamage::is_refusal_code(&refusal.code) =>
        {
            SubmitError::NotSent(refusal.message.clone())
        }
        _ => unreachable(&error),
    }
}

fn unreachable(error: &impl std::fmt::Display) -> SubmitError {
    SubmitError::Unknown(format!("ck-motor can't be reached: {error}"))
}

/// Sends one operation to ck-motor. `what` completes "is too old to ...".
pub(super) async fn call<T: serde::de::DeserializeOwned>(
    operation: &str,
    request: impl serde::Serialize,
    what: &str,
) -> Result<T, String> {
    let workspace =
        std::env::current_dir().map_err(|_| "the current directory is unavailable".to_owned())?;
    let text = |failure| match failure {
        SubmitError::NotSent(message)
        | SubmitError::CapabilityUnavailable(message)
        | SubmitError::Unknown(message) => message,
    };
    let mut client = SubcClient::connect_for_attach(&workspace)
        .await
        .map_err(|failure| text(unreachable(&text(failure))))?;
    if operation == builds::OPERATION {
        client.harness = builds::HARNESS;
    }
    client.open_route(route_failure).await.map_err(text)?;
    let route = client.route.lock().await;
    let bytes = client
        .consumer
        .request(
            &route.as_ref().expect("connected route").handle,
            direct_envelope(operation, request, None),
            CallOptions {
                timeout: CALL_TIMEOUT,
                ..CallOptions::default()
            },
        )
        .await
        .map_err(|error| failure(&error, what))?;
    serde_json::from_slice(&bytes).map_err(|_| "ck-motor gave an unreadable answer".into())
}
