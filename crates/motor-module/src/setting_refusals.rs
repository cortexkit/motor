//! What a caller reads when a setting that is off stops its request. Each text
//! says what is off and how to turn it on, because the caller is often a person
//! at a terminal, or an agent reporting to one, who has never seen the settings.
//!
//! Callers may match the beginning of these texts, so every text starts with
//! the words it had before it named the setting.

/// The refusal of a network request on a platform whose jobs never get network.
/// No setting changes it, so it names none.
pub(crate) const NETWORK_UNAVAILABLE: &str =
    "outbound network for remote jobs is not available yet; run without net";

fn turn_on(setting: &str) -> String {
    format!(
        "set `{setting}` to `true` in the settings of the module `motor`, on the Settings page \
         or in `motor.jsonc` in the CortexKit config folder"
    )
}

/// A job named a memory size while `memory_sizes` is off.
pub(crate) fn memory_sizes_off() -> String {
    format!(
        "memory_mib requires exec-remote-memory/v1; memory_sizes is disabled, so a job can't ask \
         for a memory size; run without one, or {}",
        turn_on("memory_sizes")
    )
}

/// A Linux job asked for outbound internet while `network_routing` is off.
pub(crate) fn network_routing_off() -> String {
    format!(
        "{NETWORK_UNAVAILABLE}, or turn on internet access for Linux jobs, which is off: {}",
        turn_on("network_routing")
    )
}

/// A terminal or script called while `admit_direct_exec` is off. `refusal` is
/// the short refusal of the bind or the request.
pub(crate) fn direct_exec_off(refusal: &str) -> String {
    format!(
        "{refusal}: running remote jobs from a terminal or script is off; to turn it on, {}",
        turn_on("admit_direct_exec")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use motor_protocol::{Outcome, RefusalReason, TerminalRecord, REFUSAL_DETAIL_MAX_BYTES};

    #[test]
    fn a_terminal_shows_the_setting_and_where_to_turn_it_on() {
        for (reason, detail, beginning, setting) in [
            (
                RefusalReason::RequestRejected,
                memory_sizes_off(),
                "memory_mib requires exec-remote-memory/v1; memory_sizes is disabled",
                "memory_sizes",
            ),
            (
                RefusalReason::NetworkUnsupported,
                network_routing_off(),
                "outbound network for remote jobs is not available yet; run without net",
                "network_routing",
            ),
        ] {
            assert!(detail.starts_with(beginning), "{detail}");
            // A longer detail is cut at its end, which is where the way out is.
            assert!(detail.len() < REFUSAL_DETAIL_MAX_BYTES);
            let terminal = TerminalRecord::new(
                uuid::Uuid::now_v7(),
                Outcome::RefusedBeforeStart { reason },
                0,
                0,
                0,
            )
            .with_refusal_detail(detail);
            let mut shown = Vec::new();
            assert_eq!(
                crate::cli::settle(&terminal, &mut shown),
                crate::cli::EXIT_REFUSED
            );
            let shown = String::from_utf8(shown).unwrap();
            assert!(
                shown.contains(&format!(
                    "set `{setting}` to `true` in the settings of the module `motor`"
                )),
                "{shown}"
            );
            assert!(shown.contains("`motor.jsonc`"), "{shown}");
        }
    }
}
