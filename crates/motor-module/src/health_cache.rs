use crate::Config;
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;
use subc_client_rs::{HealthReport, HealthStatus};
use tokio::time::Instant;

pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(15);
pub(crate) const ACCOUNT_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
pub(crate) const SAMPLE_TIMEOUT: Duration = Duration::from_secs(10);
const STALE_AFTER: Duration = Duration::from_secs(120);
const FAILURE_LIMIT: u32 = 3;

pub(crate) struct HealthCache {
    created: Instant,
    last_account_success: Option<Instant>,
    last_refresh: Option<Instant>,
    failures: u32,
    pub(crate) config: Config,
    pub(crate) windows: Vec<Value>,
    pub(crate) macos: Option<Value>,
    pub(crate) account: Option<Value>,
    pub(crate) jobs: Option<Value>,
}

impl Default for HealthCache {
    fn default() -> Self {
        Self {
            created: Instant::now(),
            last_account_success: None,
            last_refresh: None,
            failures: 0,
            config: Config::default(),
            windows: Vec::new(),
            macos: None,
            account: None,
            jobs: None,
        }
    }
}

pub(crate) fn availability(status: &str, reason: Option<&str>) -> Value {
    let mut value = json!({"status": status});
    if let Some(reason) = reason {
        value["reason"] = json!(reason);
    }
    value
}

pub(crate) fn account_health(check: crate::hosted::check::Check) -> Value {
    let refused = matches!(check.broker_status, Some(401 | 403));
    let accepted = check
        .broker_status
        .is_some_and(|status| (200..300).contains(&status));
    json!({
        "sign_in": match check.status.as_str() {
            "ok" if !refused => "signed in",
            "transient" => "not confirmed; retry sign-in",
            _ => "not signed in; sign in with ck",
        },
        "broker": if accepted { "ok" } else { "unavailable" },
    })
}

impl HealthCache {
    pub(crate) fn new(config: Config) -> Self {
        Self {
            config,
            ..Default::default()
        }
    }

    /// A skipped account check advances sampler freshness without changing the
    /// age or failure count of the last account sample.
    pub(crate) fn update(&mut self, account_completed: Option<bool>, now: Instant) {
        self.last_refresh = Some(now);
        match account_completed {
            Some(true) => {
                self.last_account_success = Some(now);
                self.failures = 0;
            }
            Some(false) => self.failures = self.failures.saturating_add(1),
            None => {}
        }
    }

    pub(crate) fn report(&self, now: Instant) -> HealthReport {
        self.report_with_refusal(now, None)
    }

    pub(crate) fn report_with_refusal(&self, now: Instant, refusal: Option<&str>) -> HealthReport {
        let stalled =
            now.saturating_duration_since(self.last_refresh.unwrap_or(self.created)) >= STALE_AFTER;
        let fresh = self.last_refresh.is_some() && !stalled;
        let account_stale = match self.last_account_success {
            // The account check is not due on every sampler round. Allow for
            // its normal interval before applying the same staleness grace.
            Some(at) => now.saturating_duration_since(at) >= ACCOUNT_REFRESH_INTERVAL + STALE_AFTER,
            None => now.saturating_duration_since(self.created) >= STALE_AFTER,
        };
        let degraded = stalled || account_stale || self.failures >= FAILURE_LIMIT;
        let unavailable = || {
            availability(
                "unavailable",
                Some("connection not confirmed; check network and retry"),
            )
        };
        let windows = if self
            .config
            .target(Some(&motor_protocol::Platform::Windows))
            .is_err()
        {
            availability("unavailable", Some("not set up on this machine"))
        } else if !fresh {
            unavailable()
        } else if self.windows.iter().any(|runner| {
            runner["reachable"] == true
                && runner["busy"] == false
                && runner["admission_blocked"].is_null()
        }) {
            availability("available", None)
        } else if self.windows.iter().any(|runner| {
            runner["reachable"] == true
                && runner["busy"] == true
                && runner["admission_blocked"].is_null()
        }) {
            availability("busy (queueing)", None)
        } else if let Some(reason) = self
            .windows
            .iter()
            .filter(|runner| runner["reachable"] == true)
            .find_map(|runner| runner["admission_blocked"].as_str())
        {
            availability("unavailable", Some(reason))
        } else {
            unavailable()
        };
        let macos = if self.config.macos_runner.is_none() {
            availability("unavailable", Some("not set up on this machine"))
        } else if fresh
            && self
                .macos
                .as_ref()
                .is_some_and(|sample| sample["reachable"] == true)
        {
            if self
                .macos
                .as_ref()
                .is_some_and(|sample| sample["busy"] == true)
            {
                availability("busy (queueing)", None)
            } else {
                availability("available", None)
            }
        } else {
            unavailable()
        };
        let mut connection = json!({
            "broker": "unavailable",
            "sign_in": "not confirmed; sign in with ck",
        });
        let account = self.account.as_ref().filter(|_| fresh && !account_stale);
        connection["sign_in"] = account
            .map_or(json!("not confirmed; sign in with ck"), |account| {
                account["sign_in"].clone()
            });
        connection["broker"] =
            account.map_or(json!("unavailable"), |account| account["broker"].clone());
        let linux = if connection["sign_in"] != "signed in" {
            availability("unavailable", Some("sign in with ck, then retry"))
        } else if connection["broker"] != "ok" {
            availability(
                "unavailable",
                Some("broker connection not confirmed; check network and retry"),
            )
        } else {
            // The tenant read confirms the bearer, not fleet capacity or lease
            // admission. Local placement waits show queueing.
            availability("available", Some("requests accepted"))
        };
        let mut platforms = json!({"linux": linux, "windows": windows, "macos": macos});
        let jobs = self.jobs.as_ref().filter(|_| fresh);
        if let Some(jobs) = jobs {
            for platform in ["linux", "windows", "macos"] {
                if jobs[platform]["waiting_for_capacity"].as_u64().unwrap_or(0) > 0
                    && platforms[platform]["status"] == "available"
                {
                    platforms[platform] = availability("busy (queueing)", None);
                }
            }
        }
        if let Some(reason) = refusal {
            connection["error"] = json!(reason);
            for platform in ["linux", "windows", "macos"] {
                platforms[platform] = availability(
                    "unavailable",
                    Some("module not ready; check ck daemon and retry"),
                );
            }
        }
        let machine = machine_name();
        // Lead with the refusal so failing health summaries expose the cause before context.
        let mut detail = match refusal {
            Some(reason) => format!("{reason}; {machine}: daemon running"),
            None => format!("{machine}: daemon running"),
        };
        detail.push_str(&format!(
            "; broker {}; sign-in: {}",
            connection["broker"].as_str().unwrap(),
            connection["sign_in"].as_str().unwrap()
        ));
        for platform in ["linux", "windows", "macos"] {
            let status = platforms[platform]["status"].as_str().unwrap();
            let reason = platforms[platform]["reason"].as_str();
            if status == "unavailable" && reason == Some("not set up on this machine") {
                detail.push_str(&format!("; {platform}: not set up on this machine"));
                continue;
            }
            let label = if status == "busy (queueing)" {
                "busy"
            } else {
                status
            };
            detail.push_str(&format!("; {platform}: {label}"));
            if let Some(reason) = reason {
                detail.push_str(&format!(" ({reason})"));
            }
            if status == "unavailable" {
                continue;
            }
            if let Some(jobs) = jobs {
                for (key, label) in [
                    ("running", "running"),
                    ("waiting_for_capacity", "waiting for capacity"),
                ] {
                    let count = jobs[platform][key].as_u64().unwrap_or(0);
                    if count > 0 {
                        detail.push_str(&format!(", {count} {label}"));
                    }
                }
                let unknown = jobs[platform]["unknown"].as_u64().unwrap_or(0);
                if unknown > 0 {
                    detail.push_str(&format!(
                        ", {unknown} job states not confirmed; ck motor attach JOB_ID --status"
                    ));
                }
            }
        }
        if let Some(reason) = self
            .windows
            .iter()
            .find_map(|runner| runner["admission_blocked"].as_str())
        {
            detail.push_str(&format!("; windows admission: {reason}"));
        }
        if jobs.is_none() {
            detail.push_str("; job state not confirmed yet");
        }
        HealthReport {
            summary: None,
            status: if refusal.is_some() {
                HealthStatus::Failing
            } else if degraded {
                HealthStatus::Degraded
            } else {
                HealthStatus::Ok
            },
            detail: Some(detail),
            metrics: Some(json!({
                "daemon": "running", "connection": connection, "platforms": platforms,
                "machine": {"name": machine, "jobs": jobs},
            })),
        }
    }
}

fn machine_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        std::process::Command::new("hostname")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "this machine".into())
    })
}

#[derive(Default)]
pub(crate) struct Sampler(pub Option<tokio::task::JoinHandle<()>>);

impl Drop for Sampler {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}
#[cfg(test)]
#[path = "health_cache_tests.rs"]
mod tests;
