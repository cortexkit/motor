use crate::causes;
use crate::hosted::check::{CLIENT_TOO_OLD, CLOCK_IS_BEHIND};
use crate::storage::StoreDamage;
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;
use subc_client_rs::{Causes, HealthReport, HealthStatus};
use tokio::time::Instant;

pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(15);
pub(crate) const ACCOUNT_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
pub(crate) const SAMPLE_TIMEOUT: Duration = Duration::from_secs(10);
const STALE_AFTER: Duration = Duration::from_secs(120);
const FAILURE_LIMIT: u32 = 3;
const CHECKING: &str = "not confirmed yet; checking";

pub(crate) struct HealthCache {
    created: Instant,
    last_account_success: Option<Instant>,
    last_refresh: Option<Instant>,
    failures: u32,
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

const VAULT_LOCKED: &str =
    "not confirmed; the vault is locked since this computer started; run `ck auth unlock`";
const NOT_SIGNED_IN: &str = "not signed in; sign in with ck";
const NOT_CONFIRMED: &str = "not confirmed";
const PERMISSION_MISSING: &str = "not checked; Remote Builds lacks permission to use the account";
const CHECK_RETRY: &str = "not confirmed; Remote Builds will check again";

/// Why no build can start now: for a platform in the operator's detail, and the one
/// sentence that `ck health` and the app show instead of "Running normally". The
/// sentence can be at most 200 characters long and can hold only one command, at its
/// end, or the service drops it. It never changes the status: being signed out, for
/// example, is no fault of the module, so the status stays ok.
#[derive(Clone, Copy)]
struct Hindrance {
    translation: causes::Reason,
    reason: &'static str,
    summary: &'static str,
}

const NOT_STARTED: Hindrance = Hindrance {
    translation: causes::MODULE_NOT_READY,
    reason: "module not ready; check the CortexKit service and retry",
    summary: "Remote Builds isn't ready, so no build can start. If this stays so, run `ck module restart motor`",
};
const FIRST_CHECK: Hindrance = Hindrance {
    translation: causes::CHECKING_SIGN_IN,
    reason: "checking your sign-in; try again shortly",
    summary: "Remote Builds is checking your sign-in. That takes less than a minute",
};
const LOCKED: Hindrance = Hindrance {
    translation: causes::VAULT_LOCKED,
    reason: "unlock the vault with `ck auth unlock`, then retry",
    summary: "No build can start, because the vault is locked since this computer started. Run `ck auth unlock`",
};
const SIGNED_OUT: Hindrance = Hindrance {
    translation: causes::SIGN_IN_REQUIRED,
    reason: "sign in with ck, then retry",
    summary: "Builds need a CortexKit account. Sign in with `ck account login`",
};
const NO_PERMISSION: Hindrance = Hindrance {
    translation: causes::ACCOUNT_PERMISSION_MISSING,
    reason: "Remote Builds lacks permission to use the account; check the installation",
    summary: causes::ACCOUNT_PERMISSION_MESSAGE,
};
const NO_ACCOUNT_SERVICE: Hindrance = Hindrance {
    translation: causes::ACCOUNT_UNAVAILABLE,
    reason: "account service not reached; check network and retry",
    summary: "The account service can't be reached, so no new build can start. Check your network; Remote Builds keeps trying",
};
const NO_CHECK: Hindrance = Hindrance {
    translation: causes::SIGN_IN_UNCONFIRMED,
    reason: "sign-in not confirmed; check network and retry",
    summary: "Remote Builds can't check your sign-in. Check your network. If this stays so, run `ck module restart motor`",
};
const TOO_OLD: Hindrance = Hindrance {
    translation: causes::UPDATE_REQUIRED,
    reason: "this ck-motor is too old for the build servers; run `ck upgrade`",
    summary: "No build can start, because Remote Builds is too old for the build servers. Run `ck upgrade`",
};
const CLOCK_BEHIND: Hindrance = Hindrance {
    translation: causes::CLOCK_BEHIND,
    reason: "this computer's clock is behind; set it to the right time",
    summary:
        "No build can start, because this computer's clock is behind. Set it to the right time",
};
const NO_BROKER: Hindrance = Hindrance {
    translation: causes::BUILD_SERVICE_UNAVAILABLE,
    reason: "broker connection not confirmed; check network and retry",
    summary: "The build servers can't be reached, so no new build can start. Check your network; Remote Builds keeps trying",
};
const NOT_ENABLED: Hindrance = Hindrance {
    translation: causes::ACCOUNT_NOT_ENABLED,
    reason: crate::hosted::account::NOT_ENABLED,
    summary: "This account isn't enabled for Remote Builds. To use another CortexKit account, run `ck account login`",
};

/// `enabled` is what the broker says about the account, if it says anything.
pub(crate) fn account_health(check: crate::hosted::check::Check, enabled: Option<bool>) -> Value {
    let refused = matches!(check.broker_status, Some(401 | 403));
    let accepted = check
        .broker_status
        .is_some_and(|status| (200..300).contains(&status));
    json!({
        "sign_in": match check.status.as_str() {
            // The account gave a token.
            CLIENT_TOO_OLD | CLOCK_IS_BEHIND => "signed in",
            "ok" if !refused => "signed in",
            "transient" => CHECK_RETRY,
            "vault_locked" => VAULT_LOCKED,
            // Permission is checked before the vault looks for a sign-in.
            "not_found" => PERMISSION_MISSING,
            "auth_required" => NOT_SIGNED_IN,
            _ => NOT_CONFIRMED,
        },
        "broker": if accepted { "ok" } else { "unavailable" },
        "enabled": enabled,
        "check": check.status,
    })
}

impl HealthCache {
    /// A skipped account check advances sampler freshness without changing the
    /// age or failure count of the last account sample.
    pub(crate) fn update(&mut self, account_completed: Option<bool>, now: Instant) {
        self.last_refresh = Some(now);
        if let Some(completed) = account_completed {
            self.update_account(completed, now);
        }
    }

    pub(crate) fn update_account(&mut self, completed: bool, now: Instant) {
        match completed {
            true => {
                self.last_account_success = Some(now);
                self.failures = 0;
            }
            false => self.failures = self.failures.saturating_add(1),
        }
    }

    pub(crate) fn sample(
        &self,
        now: Instant,
        refusal: Option<&str>,
        damage: Option<StoreDamage>,
    ) -> (HealthReport, Option<Causes>) {
        let refusal = damage.map(StoreDamage::message).or(refusal);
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
        let mut connection = json!({
            "broker": "unavailable",
            "sign_in": NOT_CONFIRMED,
        });
        let account = self.account.as_ref().filter(|_| fresh && !account_stale);
        // The first check can wait for the vault to recognise ck-motor. Until it
        // answers, nothing is known about the sign-in, so don't ask for one.
        let first_check = self.account.is_none()
            && self.last_account_success.is_none()
            && self.failures == 0
            && now.saturating_duration_since(self.created)
                < crate::vault::startup::WINDOW + SAMPLE_TIMEOUT;
        connection["sign_in"] =
            account.map_or(json!(NOT_CONFIRMED), |account| account["sign_in"].clone());
        connection["broker"] =
            account.map_or(json!("unavailable"), |account| account["broker"].clone());
        if first_check {
            connection["sign_in"] = json!(CHECKING);
        }
        let checked = account.and_then(|account| account["check"].as_str());
        let hindrance = if let Some(damage) = damage {
            Some(Hindrance {
                translation: damage.reason(),
                reason: damage.message(),
                summary: damage.message().trim_end_matches('.'),
            })
        } else if refusal.is_some() {
            Some(NOT_STARTED)
        } else if first_check {
            Some(FIRST_CHECK)
        } else if checked == Some(CLIENT_TOO_OLD) {
            Some(TOO_OLD)
        } else if checked == Some(CLOCK_IS_BEHIND) {
            Some(CLOCK_BEHIND)
        } else {
            match connection["sign_in"].as_str() {
                Some(VAULT_LOCKED) => Some(LOCKED),
                Some(CHECK_RETRY) => Some(NO_ACCOUNT_SERVICE),
                Some(PERMISSION_MISSING) => Some(NO_PERMISSION),
                Some(NOT_SIGNED_IN) => Some(SIGNED_OUT),
                Some("signed in") if connection["broker"] != "ok" => Some(NO_BROKER),
                Some("signed in") => account
                    .filter(|account| account["enabled"] == false)
                    .map(|_| NOT_ENABLED),
                _ => Some(NO_CHECK),
            }
        };
        // The tenant read confirms the bearer, not fleet capacity or lease
        // admission. Local placement waits show queueing.
        let hosted = match hindrance {
            Some(hindrance) => availability("unavailable", Some(hindrance.reason)),
            None => availability("available", Some("requests accepted")),
        };
        let mut platforms = json!({"linux": hosted, "windows": hosted, "macos": hosted});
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
        }
        let machine = machine_name();
        // Lead with the refusal so failing health summaries expose the cause before context.
        let mut detail = match refusal {
            Some(reason) => format!("{reason}; {machine}: CortexKit service running"),
            None => format!("{machine}: CortexKit service running"),
        };
        detail.push_str(&format!(
            "; broker {}; sign-in: {}",
            connection["broker"].as_str().unwrap(),
            connection["sign_in"].as_str().unwrap()
        ));
        for platform in ["linux", "windows", "macos"] {
            let status = platforms[platform]["status"].as_str().unwrap();
            let reason = platforms[platform]["reason"].as_str();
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
        if jobs.is_none() {
            detail.push_str("; job state not confirmed yet");
        }
        let report = HealthReport {
            summary: hindrance.map(|hindrance| hindrance.summary.into()),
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
        };
        // The summary and the cause describe the same sample. Never put the
        // operator's refusal text or machine name into a translated message.
        let causes = hindrance
            .and_then(|h| Causes::from_object(&json!({"causes": [h.translation.cause()]})));
        (report, causes)
    }
}

fn machine_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        crate::child_process::command("hostname")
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
