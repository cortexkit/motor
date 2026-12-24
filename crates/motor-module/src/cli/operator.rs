//! What the commands that act on any build of this computer share: `ck motor
//! list`, `ck motor first` and `ck motor cancel --any`. They name no job
//! secret, so they skip the attach machinery of the other commands.

use super::{direct_envelope, SubcClient};
use std::time::Duration;
use subc_client_rs::{CallError, CallOptions};

/// The module may have to renew the account's sign-in and ask the broker a
/// second time, each step with its own 15-second limit.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Set to `1` by the agent's shell tool in the shells of its workers. A worker
/// doesn't know what else waits or who needs it, so whoever gave it the work
/// decides. This prevents mistakes, not misuse: anyone can unset it.
const WORKER_SHELL: &str = "AFT_GH_SHIM_WORKER";

/// In a worker's shell, says whom to ask to do `what` with `command`.
pub(super) fn refuses_worker(name: &str, what: &str, command: &str) -> bool {
    let worker = std::env::var_os(WORKER_SHELL).is_some_and(|value| value == "1");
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

/// Sends one operation to ck-motor. `what` completes "is too old to ...".
pub(super) async fn call<T: serde::de::DeserializeOwned>(
    operation: &str,
    request: impl serde::Serialize,
    what: &str,
) -> Result<T, String> {
    let workspace =
        std::env::current_dir().map_err(|_| "the current directory is unavailable".to_owned())?;
    let client = SubcClient::connect(&workspace)
        .await
        .map_err(|message| format!("ck-motor can't be reached: {message}"))?;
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
