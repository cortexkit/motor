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

/// Set while the account's own limit on what its builds may take up at once
/// keeps this job waiting, not a lack of servers. It holds only until the
/// broker's next answer.
#[derive(Clone, Copy)]
pub(super) enum AccountLimit {
    /// The account's builds take up as much as they may at once.
    Room {
        max_vcpus: u64,
        max_mem_mib: u64,
        used_vcpus: u64,
        used_mem_mib: u64,
    },
    /// What is left of the build budget is set aside for the account's other
    /// builds. Each gives back what it didn't need when it ends.
    BudgetReserved,
}

impl AccountLimit {
    /// `None` when the job waits for another reason, or when a number is
    /// missing: the wait then reads as an ordinary wait for capacity.
    pub(super) fn from_refusal(reply: &Value) -> Option<Self> {
        if reply["reason"] == "budget_reserved" {
            return Some(Self::BudgetReserved);
        }
        let limit = (reply["reason"] == "account_limit").then(|| &reply["account_limit"])?;
        Some(Self::Room {
            max_vcpus: limit["max_vcpus"].as_u64()?,
            max_mem_mib: limit["max_mem_mib"].as_u64()?,
            used_vcpus: limit["used_vcpus"].as_u64()?,
            used_mem_mib: limit["used_mem_mib"].as_u64()?,
        })
    }

    pub(super) fn text(self) -> String {
        match self {
            Self::Room {
                max_vcpus,
                max_mem_mib,
                used_vcpus,
                used_mem_mib,
            } => format!(
                "this account may use {max_vcpus} vCPUs and {} GiB at once, and {used_vcpus} and {} are taken",
                max_mem_mib / 1024,
                used_mem_mib.div_ceil(1024),
            ),
            Self::BudgetReserved => {
                "other jobs on this account have reserved build time this job needs".into()
            }
        }
    }
}

/// What a lease refusal says about the overflow machines. It holds only until
/// the broker's next answer.
#[derive(Clone, Copy, Default)]
pub(super) struct OverflowLimits {
    /// The request didn't allow overflow, and overflow machines take builds at
    /// the moment. Without this word no advice may promise that a build starts
    /// sooner there: overflow can be closed for weeks.
    open: bool,
    timeout_s: Option<u64>,
    vcpus: Option<u64>,
    memory_gib: Option<u64>,
}

impl OverflowLimits {
    pub(super) fn from_refusal(reply: &Value) -> Self {
        let open = reply["overflow_open"] == true;
        let overflow = &reply["overflow"];
        let Some(reasons) = overflow["blocked_by"].as_array() else {
            return Self {
                open,
                ..Self::default()
            };
        };
        let limit = |reason, field: &str| {
            reasons
                .iter()
                .any(|value| value.as_str() == Some(reason))
                .then(|| overflow[field].as_u64().filter(|&value| value > 0))
                .flatten()
        };
        Self {
            open,
            timeout_s: limit("time_limit", "max_timeout_s"),
            vcpus: limit("vcpus", "max_vcpus"),
            memory_gib: limit("memory", "max_mem_mib")
                .map(|mib| mib / 1024)
                .filter(|&gib| gib > 0),
        }
    }
}

/// The largest `ahead` the broker sends. It stands for that many or more.
const AHEAD_LIMIT: u64 = 64;

/// What a lease refusal says about the queue for macOS and Windows servers.
/// It holds only until the broker's next answer.
#[derive(Clone, Copy)]
pub(super) struct BrokerQueue {
    /// Builds the broker will place before this one, up to `AHEAD_LIMIT`.
    ahead: u64,
    /// When every server that could take the job is reserved: the earliest end
    /// of those reservations, in Unix milliseconds. Each states its latest end
    /// and usually ends sooner.
    reserved_until_ms: Option<u64>,
}

impl BrokerQueue {
    /// `None` when the reply says nothing about the queue, or says it in a form
    /// this build doesn't know.
    pub(super) fn from_refusal(reply: &Value) -> Option<Self> {
        let queue = reply.get("queue")?;
        Some(Self {
            ahead: queue
                .get("ahead")?
                .as_u64()
                .filter(|&ahead| ahead <= AHEAD_LIMIT)?,
            reserved_until_ms: match queue.get("reserved_until_ms") {
                Some(until) => Some(until.as_u64()?),
                None => None,
            },
        })
    }

    /// The hint in ever shorter words, for texts with a length limit.
    fn texts(self, now_ms: u64) -> [String; 3] {
        let ahead: String = match self.ahead {
            0 => "next in line".into(),
            1 => "1 build ahead".into(),
            AHEAD_LIMIT => format!("{AHEAD_LIMIT} or more builds ahead"),
            ahead => format!("{ahead} builds ahead"),
        };
        let Some(until) = self.reserved_until_ms.filter(|&until| until > now_ms) else {
            return std::array::from_fn(|_| ahead.clone());
        };
        let until = utc_time(until, now_ms);
        [
            format!("the server is reserved, until {until} at the latest"),
            format!("reserved, until {until} at the latest"),
            format!("reserved, ends by {until}"),
        ]
        .map(|reserved| format!("{ahead}; {reserved}"))
    }
}

/// The minute in which something began.
pub(super) fn utc_since(at_ms: u64, now_ms: u64) -> String {
    utc_time(at_ms - at_ms % 60_000, now_ms)
}

/// A time to the minute, rounded up, with its date unless that is today.
fn utc_time(at_ms: u64, now_ms: u64) -> String {
    const DAY_MINUTES: u64 = 24 * 60;
    let minutes = at_ms.div_ceil(60_000);
    let (day, minute) = (minutes / DAY_MINUTES, minutes % DAY_MINUTES);
    let clock = format!("{:02}:{:02} UTC", minute / 60, minute % 60);
    if day == now_ms / 60_000 / DAY_MINUTES {
        return clock;
    }
    let (day, month) = day_and_month(day);
    format!("{day} {month} {clock}")
}

/// The Gregorian day and month of a day counted from 1 January 1970.
fn day_and_month(unix_day: u64) -> (u64, &'static str) {
    const MONTHS: [&str; 12] = [
        "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec", "Jan", "Feb",
    ];
    // Count from 1 March 0000: a leap day then ends its year, and the calendar
    // repeats every 400 years (146,097 days).
    let day = (unix_day + 719_468) % 146_097;
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    // The months from March alternate in length so that five take 153 days.
    let month = (5 * day + 2) / 153;
    (day - (153 * month + 2) / 5 + 1, MONTHS[month as usize])
}

#[derive(Clone, Copy, Default)]
pub(crate) struct WaitHint {
    /// The job needs a macOS or Windows server. The broker reports its queue
    /// only for those jobs, and the limits of the overflow machines and the
    /// advice about network access apply only to Linux jobs.
    pub(super) fixed_vm: bool,
    pub(super) queue: Option<BrokerQueue>,
    pub(super) overflow: OverflowLimits,
    pub(super) network: bool,
    /// The job came from `ck motor run`, so the advice can name its flag.
    pub(super) command_line: bool,
    pub(super) order: ProjectOrder,
    pub(super) account_limit: Option<AccountLimit>,
}

impl WaitHint {
    /// The wait text that replaces the usual one: another build of the project
    /// goes first, or the account has reached its own limit.
    pub(crate) fn special_wait(self) -> Option<String> {
        self.project_first().or_else(|| {
            self.account_limit
                .map(|limit| format!("waiting for a server; {}", limit.text()))
        })
    }

    /// The wait text when another build of the project goes first.
    pub(crate) fn project_first(self) -> Option<String> {
        self.order
            .first_job
            .map(|id| format!("{PROJECT_FIRST_LABEL}: {}", short_id(id)))
    }

    /// Adds the job's place in the broker's queue to a wait text, then the
    /// advice for a sooner start.
    pub(crate) fn append_wait(self, text: &mut String, max_bytes: usize) {
        self.append_wait_at(text, max_bytes, super::now_s() * 1000);
    }

    fn append_wait_at(self, text: &mut String, max_bytes: usize, now_ms: u64) {
        if let Some(queue) = self.queue {
            let part = queue
                .texts(now_ms)
                .into_iter()
                .find(|part| text.len() + 2 + part.len() <= max_bytes);
            if let Some(part) = part {
                text.push_str("; ");
                text.push_str(&part);
            }
        }
        self.append(text, max_bytes);
    }

    /// Adds only the advice for a sooner start, in the first form that fits.
    pub(crate) fn append(self, text: &mut String, max_bytes: usize) {
        for (compact, name_flag) in [(false, true), (true, true), (true, false)] {
            let Some(advice) = self.advice(compact, name_flag) else {
                return;
            };
            if text.len() + 2 + advice.len() <= max_bytes {
                text.push_str("; ");
                text.push_str(&advice);
                return;
            }
        }
    }

    fn advice(self, compact: bool, name_flag: bool) -> Option<String> {
        let changes = self.changes_for_overflow(compact);
        let flag =
            (name_flag && self.command_line && self.overflow.open).then_some("--allow-spill");
        // A job over the overflow limits needs both the smaller request and the
        // flag, so they form one piece of advice.
        let advice = match (changes, flag) {
            (Some(changes), Some(flag)) => format!("{changes} with {flag}"),
            (Some(changes), None) => changes,
            (None, flag) => flag?.to_owned(),
        };
        Some(format!("{advice} can start sooner"))
    }

    /// What the request would have to be to fit on an overflow machine, when it
    /// doesn't fit as it is.
    fn changes_for_overflow(self, compact: bool) -> Option<String> {
        let limits = self.overflow;
        let network = self.network && limits.open;
        let timeout = limits.timeout_s.map(|seconds| time_limit(seconds, compact));
        let vcpus = limits.vcpus.map(|n| format!("{n} vCPUs"));
        let memory = limits.memory_gib.map(|n| format!("{n} GiB"));
        let mut parts: Vec<_> = [timeout, vcpus, memory].into_iter().flatten().collect();
        if parts.is_empty() {
            return network.then(|| "jobs without network access".into());
        }
        if !compact && !network && parts.len() == 1 && limits.timeout_s.is_some() {
            Some(format!("a time limit of {} or less", parts[0]))
        } else {
            if network {
                parts.push("no network".into());
            }
            let last = parts.pop().unwrap();
            let list = if parts.is_empty() {
                last
            } else {
                format!("{} and {last}", parts.join(", "))
            };
            Some(match (network, compact) {
                (true, false) => format!("jobs with at most {list}"),
                (true, true) => format!("up to {list}"),
                (false, _) => format!("at most {list}"),
            })
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 2026-12-23 04:10 UTC.
    const NOW_MS: u64 = 1_797_999_000_000;
    /// 2026-12-23 05:40 UTC.
    const END_MS: u64 = 1_798_004_400_000;
    const DAY_MS: u64 = 86_400_000;
    const WAIT: &str = "waiting for a host with room for 4 vCPUs";

    fn wait_text(reply: &Value, start: &str, max_bytes: usize) -> String {
        let hint = WaitHint {
            fixed_vm: true,
            queue: BrokerQueue::from_refusal(reply),
            ..WaitHint::default()
        };
        let mut text = start.to_owned();
        hint.append_wait_at(&mut text, max_bytes, NOW_MS);
        text
    }

    #[test]
    fn the_queue_hint_names_builds_ahead_and_the_end_of_a_reservation() {
        for (queue, expected) in [
            (json!({"ahead":0}), "; next in line"),
            (json!({"ahead":1}), "; 1 build ahead"),
            (json!({"ahead":5}), "; 5 builds ahead"),
            (json!({"ahead":63}), "; 63 builds ahead"),
            (json!({"ahead":64}), "; 64 or more builds ahead"),
            (
                json!({"ahead":5, "reserved_until_ms":END_MS}),
                "; 5 builds ahead; the server is reserved, until 05:40 UTC at the latest",
            ),
            (
                json!({"ahead":0, "reserved_until_ms":END_MS - 59_999}),
                "; next in line; the server is reserved, until 05:40 UTC at the latest",
            ),
            (
                json!({"ahead":5, "reserved_until_ms":END_MS + DAY_MS}),
                "; 5 builds ahead; the server is reserved, until 24 Dec 05:40 UTC at the latest",
            ),
            (
                json!({"ahead":5, "reserved_until_ms":END_MS + 9 * DAY_MS}),
                "; 5 builds ahead; the server is reserved, until 1 Jan 05:40 UTC at the latest",
            ),
            // 2028-02-29.
            (
                json!({"ahead":5, "reserved_until_ms":END_MS + 433 * DAY_MS}),
                "; 5 builds ahead; the server is reserved, until 29 Feb 05:40 UTC at the latest",
            ),
            (
                json!({"ahead":5, "reserved_until_ms":NOW_MS}),
                "; 5 builds ahead",
            ),
            (
                json!({"ahead":5, "reserved_until_ms":0}),
                "; 5 builds ahead",
            ),
            // A member added later doesn't hide the ones known here.
            (json!({"ahead":5, "later":true}), "; 5 builds ahead"),
        ] {
            let reply = json!({"error":"no_capacity", "queue":queue, "can_go_first":true});
            assert_eq!(
                wait_text(&reply, WAIT, usize::MAX),
                format!("{WAIT}{expected}"),
                "{reply}"
            );
        }
    }

    #[test]
    fn a_missing_or_malformed_queue_gives_no_hint() {
        assert_eq!(
            wait_text(&json!({"error":"no_capacity"}), WAIT, usize::MAX),
            WAIT
        );
        for queue in [
            json!(null),
            json!(5),
            json!([5]),
            json!({}),
            json!({"reserved_until_ms":END_MS}),
            json!({"ahead":65}),
            json!({"ahead":-1}),
            json!({"ahead":1.5}),
            json!({"ahead":"5"}),
            json!({"ahead":null}),
            json!({"ahead":5, "reserved_until_ms":null}),
            json!({"ahead":5, "reserved_until_ms":-1}),
            json!({"ahead":5, "reserved_until_ms":"soon"}),
        ] {
            let reply = json!({"error":"no_capacity", "queue":queue});
            assert_eq!(wait_text(&reply, WAIT, usize::MAX), WAIT, "{reply}");
        }
    }

    #[test]
    fn the_longest_queue_hint_is_shortened_to_fit_a_progress_record() {
        let start = "waiting for a host with room for 4 vCPUs and 16383 MiB";
        let reply = |ahead: u64, until: u64| json!({"error":"no_capacity", "queue":{"ahead":ahead, "reserved_until_ms":until}});
        let long = wait_text(&reply(64, END_MS + DAY_MS), start, 120);
        assert_eq!(
            long,
            format!("{start}; 64 or more builds ahead; reserved, ends by 24 Dec 05:40 UTC")
        );
        assert!(long.len() <= 120, "{}", long.len());
        assert_eq!(
            wait_text(&reply(5, END_MS), start, 120),
            format!("{start}; 5 builds ahead; reserved, until 05:40 UTC at the latest")
        );
    }
}
