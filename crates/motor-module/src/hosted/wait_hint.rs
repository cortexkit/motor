use motor_protocol::Uuid;
use serde_json::Value;

/// Starts the wait text of a job that waits because the broker keeps room for
/// another build of its project, named with `ck motor first`.
pub(crate) const PROJECT_FIRST_LABEL: &str = "another build of this project goes first";
/// Separates the wait text from the advice to run `ck motor first`, which
/// always comes last.
const FIRST_OFFER_START: &str = "; ck motor first ";
/// How long a job waits for a server before that advice is worth a line. Most
/// jobs are placed sooner.
pub(super) const FIRST_OFFER_AFTER: std::time::Duration = std::time::Duration::from_secs(120);

/// The start of a job ID that people read and `ck motor first` accepts: the
/// timestamp of its UUIDv7.
fn short_id(id: Uuid) -> String {
    id.to_string()[..crate::motor::first::MIN_PREFIX].to_owned()
}

pub(super) fn first_offer(id: Uuid) -> String {
    format!(
        "ck motor first {} puts it before this project's other waiting builds",
        short_id(id)
    )
}

pub(super) fn append_first_offer(text: &mut String, id: Uuid) {
    text.push_str("; ");
    text.push_str(&first_offer(id));
}

/// Splits a wait text into the wait itself and the `ck motor first` advice.
pub(crate) fn split_first_offer(text: &str) -> (&str, Option<&str>) {
    match text.find(FIRST_OFFER_START) {
        Some(at) => (&text[..at], Some(&text[at..])),
        None => (text, None),
    }
}

/// What a lease refusal says about the order of the project's waiting builds.
/// It holds only until the broker's next answer.
#[derive(Clone, Copy, Default)]
pub(super) struct ProjectOrder {
    /// The build the broker keeps room for instead of placing this job.
    first_job: Option<Uuid>,
    /// `ck motor first` would help: the account may use it and another build
    /// of the project waits before this job.
    pub(super) can_go_first: bool,
}

impl ProjectOrder {
    pub(super) fn from_refusal(reply: &Value) -> Self {
        Self {
            // A reason or job ID this build doesn't know leaves the wait an
            // ordinary wait for capacity.
            first_job: (reply["reason"] == "project_first")
                .then(|| reply["first_job_id"].as_str()?.parse().ok())
                .flatten(),
            can_go_first: reply["can_go_first"] == true,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct OverflowLimits {
    timeout_s: Option<u64>,
    vcpus: Option<u64>,
    memory_gib: Option<u64>,
}

impl OverflowLimits {
    pub(super) fn from_refusal(reply: &Value) -> Self {
        let overflow = &reply["overflow"];
        let Some(reasons) = overflow["blocked_by"].as_array() else {
            return Self::default();
        };
        let limit = |reason, field: &str| {
            reasons
                .iter()
                .any(|value| value.as_str() == Some(reason))
                .then(|| overflow[field].as_u64().filter(|&value| value > 0))
                .flatten()
        };
        Self {
            timeout_s: limit("time_limit", "max_timeout_s"),
            vcpus: limit("vcpus", "max_vcpus"),
            memory_gib: limit("memory", "max_mem_mib")
                .map(|mib| mib / 1024)
                .filter(|&gib| gib > 0),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct WaitHint {
    pub(super) overflow: OverflowLimits,
    pub(super) network: bool,
    pub(super) order: ProjectOrder,
}

impl WaitHint {
    /// The wait text when another build of the project goes first.
    pub(crate) fn project_first(self) -> Option<String> {
        self.order
            .first_job
            .map(|id| format!("{PROJECT_FIRST_LABEL}: {}", short_id(id)))
    }

    pub(crate) fn append(self, text: &mut String, max_bytes: usize) {
        for compact in [false, true] {
            let Some(advice) = self.advice(compact) else {
                return;
            };
            if text.len() + 2 + advice.len() <= max_bytes {
                text.push_str("; ");
                text.push_str(&advice);
                return;
            }
        }
    }

    fn advice(self, compact: bool) -> Option<String> {
        let limits = self.overflow;
        let timeout = limits.timeout_s.map(|seconds| time_limit(seconds, compact));
        let vcpus = limits.vcpus.map(|n| format!("{n} vCPUs"));
        let memory = limits.memory_gib.map(|n| format!("{n} GiB"));
        let mut parts: Vec<_> = [timeout, vcpus, memory].into_iter().flatten().collect();
        if parts.is_empty() {
            return self
                .network
                .then(|| "jobs without network access can start sooner".into());
        }
        let changes = if !compact && !self.network && parts.len() == 1 && limits.timeout_s.is_some()
        {
            format!("a time limit of {} or less", parts[0])
        } else {
            if self.network {
                parts.push("no network".into());
            }
            let last = parts.pop().unwrap();
            let list = if parts.is_empty() {
                last
            } else {
                format!("{} and {last}", parts.join(", "))
            };
            match (self.network, compact) {
                (true, false) => format!("jobs with at most {list}"),
                (true, true) => format!("up to {list}"),
                (false, _) => format!("at most {list}"),
            }
        };
        Some(format!("{changes} can start sooner"))
    }
}

fn time_limit(seconds: u64, compact: bool) -> String {
    let (n, unit, short) = if seconds.is_multiple_of(3600) {
        (seconds / 3600, "hour", "h")
    } else if seconds.is_multiple_of(60) {
        (seconds / 60, "minute", "min")
    } else {
        (seconds, "second", "s")
    };
    if compact {
        format!("{n}{short}")
    } else {
        let plural = if n == 1 { "" } else { "s" };
        format!("{n} {unit}{plural}")
    }
}
