use serde_json::Value;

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
}

impl WaitHint {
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
