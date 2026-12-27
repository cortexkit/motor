//! The line that `ck motor run` and `ck motor attach` end with when the job's
//! exit code hides a failure: a shell reports only the last part of a pipe, so
//! `failing-tests | tail` ends with 0.

use super::outcome_exit_code;
use motor_protocol::TerminalRecord;

/// What to say when a part of the command's last pipe failed although the exit
/// code is 0. Servers that don't record the parts leave the field out, so no
/// message doesn't mean that every part passed.
pub(super) fn failed_part(terminal: &TerminalRecord) -> Option<String> {
    let codes = terminal.pipestatus.as_deref()?;
    if outcome_exit_code(terminal) != 0 || codes.iter().all(|code| *code == 0) {
        return None;
    }
    let codes: Vec<_> = codes.iter().map(i32::to_string).collect();
    Some(format!(
        "a part of the last pipe failed: {}",
        codes.join(", ")
    ))
}

#[cfg(test)]
mod tests;
