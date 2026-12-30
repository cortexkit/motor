use super::{StreamFailure, SubmitError, REFUSED_BEFORE_JOB};
use crate::storage::StoreDamage;
use subc_client_rs::{CallError, NotSentCause};

pub(super) fn stream_failure(error: CallError) -> StreamFailure {
    let code = match &error {
        CallError::Module(body) if StoreDamage::is_refusal_code(&body.code) => {
            return StreamFailure {
                code: Some(body.code.clone()),
                message: body.message.clone(),
            };
        }
        CallError::OutcomeUnknown(_) => Some("outcome_unknown"),
        _ if error.close_reason().is_some() || error.is_route_dead() => Some("route_closed"),
        _ => error.code(),
    };
    StreamFailure {
        code: code.map(str::to_owned),
        message: error.to_string(),
    }
}

pub(super) fn submit_error(error: CallError, module_id: &str) -> SubmitError {
    match error {
        CallError::Module(body) if StoreDamage::is_refusal_code(&body.code) => {
            SubmitError::NotSent(body.message)
        }
        CallError::NotSent(_) | CallError::StaleRouteHandle(_) => {
            SubmitError::NotSent(error.to_string())
        }
        _ if error
            .code()
            .is_some_and(|code| REFUSED_BEFORE_JOB.contains(&code)) =>
        {
            SubmitError::NotSent(error.to_string())
        }
        _ if error.code() == Some("motor_job_not_found") => {
            SubmitError::NotSent(format!("{module_id} has no such job for this caller"))
        }
        _ => SubmitError::Unknown(error.to_string()),
    }
}

pub(super) fn connection_error(error: CallError) -> SubmitError {
    if let Some(refusal) = error
        .route_open_refusal()
        .filter(|refusal| StoreDamage::is_refusal_code(&refusal.code))
    {
        return SubmitError::NotSent(refusal.message.clone());
    }
    if error.code() == Some("capability_unprovided")
        || route_open_refusal_is_transient(error.not_sent_cause())
    {
        SubmitError::CapabilityUnavailable(error.to_string())
    } else if error.code().is_some() {
        SubmitError::NotSent(error.to_string())
    } else {
        SubmitError::Unknown(error.to_string())
    }
}

/// A route.open the daemon refused because the module was changing state, for
/// example `target_unavailable` while a new ck-motor build is placed. The SDK
/// retries these only within its own route deadline, which can end before the
/// new placement is up, so the caller keeps waiting within its own limit.
pub(super) fn route_open_refusal_is_transient(cause: Option<NotSentCause>) -> bool {
    matches!(
        cause,
        Some(NotSentCause::RouteOpenRefused { code })
            if subc_client_rs::is_retryable_route_open_code(&code)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{reattach, settle, EXIT_REFUSED};
    use motor_protocol::{Outcome, Ran, RefusalReason, TerminalRecord, Uuid};
    use serde_json::json;

    #[test]
    fn store_refusals_show_the_explanation_without_retrying() {
        for (code, message) in [
            ("store_damaged", "Keep the file and run `ck doctor`."),
            ("store_newer", "Update Remote Builds."),
        ] {
            let error = || {
                CallError::Module(
                    serde_json::from_value(json!({"code":code,"message":message})).unwrap(),
                )
            };
            assert!(!reattach::transient_call_error(&error()));
            assert!(
                matches!(submit_error(error(), "motor"), SubmitError::NotSent(text) if text == message)
            );
            let failure = stream_failure(error());
            assert_eq!(failure.code.as_deref(), Some(code));
            assert_eq!(failure.message, message);

            let terminal = TerminalRecord::new(
                Uuid::now_v7(),
                Outcome::RefusedBeforeStart {
                    reason: RefusalReason::Unknown(code.into()),
                },
                0,
                0,
                0,
            )
            .with_ran(Ran::None)
            .with_refusal_detail(message);
            let mut err = Vec::new();
            assert_eq!(settle(&terminal, &mut err), EXIT_REFUSED);
            assert_eq!(
                String::from_utf8(err).unwrap(),
                format!("ck motor run: {message}\n")
            );
        }
    }
}
