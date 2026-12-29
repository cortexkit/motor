use motor_protocol::{Outcome, TerminalRecord};
use std::io::Write;

pub(super) enum Notice {
    DiskFullAndOutputMissing,
    DiskFull,
    OutputMissing,
}

impl Notice {
    pub(super) fn from_terminal(terminal: &TerminalRecord) -> Option<Self> {
        let detail = terminal.refusal_detail.as_deref()?;
        // The specific disk-limit notice also starts with the general one.
        if detail.starts_with("rule=disk_full; output_incomplete=true;") {
            Some(Self::DiskFullAndOutputMissing)
        } else if detail.starts_with("rule=disk_full;") {
            Some(Self::DiskFull)
        } else if detail.starts_with("rule=output_incomplete;") {
            Some(Self::OutputMissing)
        } else {
            None
        }
    }

    pub(super) fn confirmed(self) -> bool {
        matches!(self, Self::DiskFullAndOutputMissing | Self::OutputMissing)
    }

    pub(super) fn disk_full(self) -> bool {
        matches!(self, Self::DiskFullAndOutputMissing | Self::DiskFull)
    }

    pub(super) fn report(self, terminal: &TerminalRecord, name: &str, err: &mut dyn Write) {
        let warning = match self {
            Self::DiskFullAndOutputMissing => {
                "This job reached its disk limit. Some output is missing. Files may be incomplete. Do not rely on the result."
            }
            Self::DiskFull => {
                "This job reached its disk limit. Output and files may be incomplete. Do not rely on the result."
            }
            Self::OutputMissing => "Some job output is missing. Do not rely on the result.",
        };
        let exit = match terminal.outcome {
            Outcome::Exit { code } => format!(" (exit code {code})"),
            Outcome::WindowsExit { code } => format!(" (Windows exit code {code})"),
            _ => String::new(),
        };
        let _ = writeln!(
            err,
            "ck motor {name}: job_id={}{exit}: {warning}",
            terminal.job_id
        );
    }
}

#[cfg(test)]
mod tests;
