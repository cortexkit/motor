use super::*;
use subc_client_rs::HealthAnswer;

impl HealthCache {
    fn report(&self, now: Instant) -> HealthReport {
        self.sample(now, None, None).0
    }

    fn answer(&self, now: Instant, refusal: Option<&str>) -> HealthAnswer {
        let (report, causes) = self.sample(now, refusal, None);
        HealthAnswer::new(report).with_causes(causes)
    }
}

#[test]
fn linux_availability_requires_the_broker_not_a_runner_sample() {
    let now = Instant::now();
    let mut cache = HealthCache::default();
    cache.update(Some(true), now);
    assert_eq!(
        cache.report(now).metrics.unwrap()["platforms"]["linux"]["status"],
        "unavailable"
    );
    cache.account = Some(json!({"sign_in": "signed in", "broker": "ok"}));
    let report = cache.report(now);
    assert!(!report.detail.unwrap().contains("Linux runner"));
    assert!(report.metrics.as_ref().unwrap()["connection"]
        .get("runner")
        .is_none());
    assert_eq!(
        report.metrics.unwrap()["platforms"]["linux"]["status"],
        "available"
    );
}

#[test]
fn busy_platform_is_healthy_without_host_telemetry() {
    let now = Instant::now();
    let mut cache = HealthCache::default();
    cache.update(Some(true), now);
    cache.account = Some(json!({"sign_in": "signed in", "broker": "ok"}));
    cache.jobs = Some(json!({"linux": {"waiting_for_capacity": 1}}));
    let report = cache.report(now);
    assert_eq!(report.status, HealthStatus::Ok);
    assert_eq!(report.summary, None);
    assert!(report.detail.as_ref().unwrap().contains("linux: busy"));
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["platforms"]["linux"]["status"], "busy (queueing)");
    for key in [
        "build_server",
        "queue_wait_1h",
        "top_repos",
        "sample_age_ms",
        "headline",
        "history",
        "hosted",
        "direct_linux_workload",
    ] {
        assert!(metrics.get(key).is_none(), "{key}");
    }
    let output = format!("{} {metrics}", report.detail.unwrap());
    for private in [
        "build server",
        "vCPU",
        "slots",
        "permits",
        "mem_available",
        "disk_free",
        "load_1m",
        "sample stale",
    ] {
        assert!(!output.contains(private), "{output}");
    }
    assert!(output.contains(machine_name()));
    assert!(!output.contains("your Mac"));
}

#[test]
fn hosted_requires_sign_in_and_broker_and_uses_local_capacity_waits() {
    let now = Instant::now();
    let mut cache = HealthCache::default();
    cache.update(Some(true), now);
    assert_eq!(
        cache.report(now).metrics.unwrap()["platforms"]["linux"]["status"],
        "unavailable"
    );
    assert_eq!(
        cache.report(now).metrics.unwrap()["platforms"]["macos"]["status"],
        "unavailable"
    );
    cache.account = Some(json!({"sign_in": "signed in", "broker": "unavailable"}));
    assert_eq!(
        cache.report(now).metrics.unwrap()["platforms"]["linux"]["status"],
        "unavailable"
    );
    assert_eq!(
        cache.report(now).metrics.unwrap()["platforms"]["macos"]["status"],
        "unavailable"
    );
    cache.account = Some(json!({"sign_in": "signed in", "broker": "ok"}));
    assert_eq!(
        cache.report(now).metrics.unwrap()["platforms"]["linux"]["status"],
        "available"
    );
    assert_eq!(
        cache.report(now).metrics.unwrap()["platforms"]["macos"],
        json!({"status":"available","reason":"requests accepted"})
    );
    cache.jobs = Some(
        json!({"linux": {"running": 1, "waiting_for_capacity": 2, "unknown": 0}, "windows": {"running": 0, "waiting_for_capacity": 0, "unknown": 0}, "macos": {"running": 0, "waiting_for_capacity": 0, "unknown": 0}}),
    );
    let report = cache.report(now);
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["platforms"]["linux"]["status"], "busy (queueing)");
    assert_eq!(metrics["platforms"]["macos"]["status"], "available");
    assert!(report
        .detail
        .unwrap()
        .contains("1 running, 2 waiting for capacity"));
}

#[test]
fn idle_cache_stales_after_two_minutes_and_recovers() {
    let now = Instant::now();
    let mut cache = HealthCache::default();
    cache.update(Some(true), now);
    assert_eq!(
        cache.report(now + Duration::from_secs(119)).status,
        HealthStatus::Ok
    );
    let stale = cache.report(now + STALE_AFTER);
    assert_eq!(stale.status, HealthStatus::Degraded);
    assert_eq!(
        stale.metrics.unwrap()["platforms"]["linux"]["status"],
        "unavailable"
    );
    assert!(!stale.detail.unwrap().contains("sample stale"));
    cache.update(Some(true), now + STALE_AFTER);
    assert_eq!(cache.report(now + STALE_AFTER).status, HealthStatus::Ok);
}

#[test]
fn a_fresh_sampler_keeps_the_account_result_until_the_next_check_is_overdue() {
    let now = Instant::now();
    let mut cache = HealthCache::default();
    cache.update(Some(true), now);
    cache.account = Some(json!({"sign_in": "signed in", "broker": "ok"}));

    let stale_at = now + ACCOUNT_REFRESH_INTERVAL + STALE_AFTER;
    let before = stale_at - Duration::from_secs(1);
    cache.update(None, before);
    let report = cache.report(before);
    assert_eq!(report.status, HealthStatus::Ok);
    assert_eq!(report.metrics.unwrap()["connection"]["broker"], "ok");

    let report = cache.report(stale_at);
    assert_eq!(report.status, HealthStatus::Degraded);
    assert_eq!(
        report.metrics.unwrap()["connection"]["broker"],
        "unavailable"
    );
}

#[test]
fn unreachable_samples_and_three_failures_degrade_and_recover() {
    let now = Instant::now();
    let mut cache = HealthCache::default();
    cache.update(Some(true), now);
    for failure in 1..=3 {
        let attempted = now + Duration::from_secs(15 * failure);
        cache.update(Some(false), attempted);
        let skipped = attempted + Duration::from_secs(1);
        cache.update(None, skipped);
        let report = cache.report(skipped);
        assert_eq!(
            report.status,
            if failure == 3 {
                HealthStatus::Degraded
            } else {
                HealthStatus::Ok
            }
        );
        assert_eq!(
            report.metrics.unwrap()["platforms"]["linux"]["status"],
            "unavailable"
        );
    }
    let recovered = now + Duration::from_secs(47);
    cache.update(Some(true), recovered);
    assert_eq!(cache.report(recovered).status, HealthStatus::Ok);
}

#[test]
fn never_sampled_cache_has_startup_grace_but_not_forever() {
    let cache = HealthCache::default();
    assert_eq!(cache.report(cache.created).status, HealthStatus::Ok);
    assert_eq!(
        cache.report(cache.created + STALE_AFTER).status,
        HealthStatus::Degraded
    );
}

#[test]
fn account_summary_excludes_claims_and_distinguishes_auth_from_connection() {
    for (status, broker_status, sign_in, broker) in [
        ("ok", Some(200), "signed in", "ok"),
        ("ok", Some(204), "signed in", "ok"),
        ("ok", Some(302), "signed in", "unavailable"),
        ("ok", Some(400), "signed in", "unavailable"),
        ("ok", Some(403), "not confirmed", "unavailable"),
        ("ok", Some(503), "signed in", "unavailable"),
        ("ok", None, "signed in", "unavailable"),
        (
            "transient",
            None,
            "not confirmed; Remote Builds will check again",
            "unavailable",
        ),
        (
            "not_found",
            None,
            "not checked; Remote Builds lacks permission to use the account",
            "unavailable",
        ),
        (
            "auth_required",
            None,
            "not signed in; sign in with ck",
            "unavailable",
        ),
    ] {
        let check = crate::hosted::check::Check {
            status: status.into(),
            retry_after_ms: Some(1000),
            broker_status,
            claims: Some(crate::hosted::check::Claims {
                aud: "cortexkit-runners".into(),
                account: "private-account-id".into(),
                iat: 1,
                exp: 2,
            }),
        };
        assert_eq!(
            account_health(check, Some(true)),
            json!({"sign_in": sign_in, "broker": broker, "enabled": true, "check": status})
        );
    }
}

#[test]
fn local_failure_preserves_failing_status_and_marks_platforms_unavailable() {
    let now = Instant::now();
    let mut cache = HealthCache::default();
    cache.update(Some(true), now);
    let (report, _) = cache.sample(now, Some("storage_lease_busy"), None);
    assert_eq!(report.status, HealthStatus::Failing);
    assert!(report.detail.unwrap().contains("storage_lease_busy"));
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["connection"]["error"], "storage_lease_busy");
    for platform in ["linux", "windows", "macos"] {
        assert_eq!(metrics["platforms"][platform]["status"], "unavailable");
    }
}

fn hosted_text_cache(now: Instant) -> HealthCache {
    let mut cache = HealthCache::default();
    cache.update(Some(true), now);
    cache.account = Some(json!({"sign_in": "signed in", "broker": "ok"}));
    cache.jobs = Some(json!({
        "linux": {"running": 0, "waiting_for_capacity": 0, "unknown": 0},
        "windows": {"running": 0, "waiting_for_capacity": 0, "unknown": 0},
        "macos": {"running": 0, "waiting_for_capacity": 0, "unknown": 0},
    }));
    cache
}

#[test]
fn hosted_text_names_machine_once_and_reports_local_windows_counts() {
    let now = Instant::now();
    let mut cache = hosted_text_cache(now);
    cache.jobs.as_mut().unwrap()["windows"] =
        json!({"running": 4, "waiting_for_capacity": 5, "unknown": 6});
    let report = cache.report(now);
    assert_eq!(report.detail.unwrap(), format!(
        "{}: CortexKit service running; broker ok; sign-in: signed in; linux: available (requests accepted); windows: busy, 4 running, 5 waiting for capacity, 6 job states not confirmed; ck motor attach JOB_ID --status; macos: available (requests accepted)",
        machine_name(),
    ));
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["machine"]["jobs"]["linux"]["running"], 0);
    assert_eq!(metrics["machine"]["jobs"]["windows"]["running"], 4);
    assert_eq!(metrics["platforms"]["windows"]["status"], "busy (queueing)");
}

#[test]
fn hosted_busy_text_only_includes_nonzero_counts() {
    let now = Instant::now();
    let mut cache = hosted_text_cache(now);
    for (running, waiting, expected) in [
        (1, 2, "busy, 1 running, 2 waiting for capacity"),
        (0, 2, "busy, 2 waiting for capacity"),
        (1, 0, "available (requests accepted), 1 running"),
    ] {
        cache.jobs.as_mut().unwrap()["linux"] =
            json!({"running": running, "waiting_for_capacity": waiting, "unknown": 0});
        let report = cache.report(now);
        assert_eq!(report.detail.unwrap(), format!(
            "{}: CortexKit service running; broker ok; sign-in: signed in; linux: {expected}; windows: available (requests accepted); macos: available (requests accepted)",
            machine_name(),
        ));
        assert_eq!(
            report.metrics.unwrap()["platforms"]["linux"]["status"],
            if waiting > 0 {
                "busy (queueing)"
            } else {
                "available"
            }
        );
    }
}

#[test]
fn unconfirmed_jobs_hint_names_the_supported_per_job_status_command() {
    let now = Instant::now();
    let mut cache = hosted_text_cache(now);
    cache.jobs.as_mut().unwrap()["linux"]["unknown"] = json!(3);
    let detail = cache.report(now).detail.unwrap();
    assert!(
        detail.contains("3 job states not confirmed; ck motor attach JOB_ID --status"),
        "{detail}"
    );
    assert!(!detail.contains("ck motor status"), "{detail}");
}

#[test]
fn unavailable_connection_text_omits_job_counts_without_hiding_metrics() {
    let now = Instant::now();
    let mut cache = hosted_text_cache(now);
    cache.jobs.as_mut().unwrap()["linux"] =
        json!({"running": 7, "waiting_for_capacity": 8, "unknown": 9});
    cache.account.as_mut().unwrap()["broker"] = json!("unavailable");
    let report = cache.report(now);
    assert_eq!(report.detail.unwrap(), format!(
        "{}: CortexKit service running; broker unavailable; sign-in: signed in; linux: unavailable (broker connection not confirmed; check network and retry); windows: unavailable (broker connection not confirmed; check network and retry); macos: unavailable (broker connection not confirmed; check network and retry)",
        machine_name(),
    ));
    assert_eq!(
        report.metrics.unwrap()["machine"]["jobs"]["linux"],
        json!({"running": 7, "waiting_for_capacity": 8, "unknown": 9})
    );
}

#[test]
fn linux_health_never_mentions_a_direct_runner() {
    let now = Instant::now();
    let mut cache = HealthCache::default();
    cache.update(Some(true), now);
    cache.account = Some(json!({"sign_in": "signed in", "broker": "ok"}));
    {
        let report = cache.report(now);
        // The caller's hostname may itself contain "runner"; inspect only the summary.
        let detail = report.detail.unwrap();
        let summary = detail
            .strip_prefix(&format!("{}: ", machine_name()))
            .unwrap_or(&detail);
        assert!(!summary.contains("runner"), "{detail}");
        let connection = report.metrics.unwrap()["connection"].clone();
        assert!(connection.get("runner").is_none());
        assert_eq!(connection["broker"], "ok");
    }
}

#[test]
fn failing_detail_leads_with_reason_before_caller_facing_summary() {
    let now = Instant::now();
    let cache = hosted_text_cache(now);
    let (report, _) = cache.sample(now, Some("module_not_initialized"), None);
    assert_eq!(report.status, HealthStatus::Failing);
    let detail = report.detail.unwrap();
    assert!(
        detail.starts_with(&format!(
            "module_not_initialized; {}: CortexKit service running;",
            machine_name(),
        )),
        "{detail}"
    );
    assert_eq!(detail.matches("module_not_initialized").count(), 1);
    assert_eq!(
        report.metrics.unwrap()["connection"]["error"],
        "module_not_initialized"
    );
}

#[test]
fn an_unanswered_first_check_asks_nobody_to_sign_in() {
    let mut cache = HealthCache::default();
    let start = cache.created;
    cache.update(None, start);
    let asks_for_sign_in = |cache: &HealthCache, now| {
        let report = cache.report(now);
        let text = format!("{} {}", report.detail.unwrap(), report.metrics.unwrap());
        text.contains("sign in with ck") || text.contains("not signed in")
    };
    let window = crate::vault::startup::WINDOW + SAMPLE_TIMEOUT;
    assert!(!asks_for_sign_in(&cache, start));
    assert!(!asks_for_sign_in(
        &cache,
        start + window - Duration::from_secs(1)
    ));
    assert!(!asks_for_sign_in(&cache, start + window));
    assert!(cache
        .report(start + window)
        .detail
        .unwrap()
        .contains("sign-in: not confirmed"));
    // A definite answer counts at once.
    cache.update(Some(true), start);
    cache.account =
        Some(json!({"sign_in": "not signed in; sign in with ck", "broker": "unavailable"}));
    assert!(asks_for_sign_in(&cache, start));
}

#[test]
fn an_account_that_is_not_enabled_is_not_called_available() {
    let now = Instant::now();
    let report = |enabled| {
        let check = crate::hosted::check::Check {
            status: "ok".into(),
            retry_after_ms: None,
            claims: None,
            broker_status: Some(200),
        };
        let mut cache = HealthCache::default();
        cache.update(Some(true), now);
        cache.account = Some(account_health(check, enabled));
        let report = cache.report(now);
        // The text says it, and the status stays ok: this is no fault of the module.
        assert_eq!(report.status, HealthStatus::Ok);
        report.detail.unwrap()
    };
    let detail = report(Some(false));
    let reason = "linux: unavailable (this account isn't enabled for Remote Builds; \
                  another CortexKit account may be)";
    assert!(detail.contains(reason), "{detail}");
    assert!(!detail.contains("requests accepted"), "{detail}");
    // An older broker doesn't say.
    for enabled in [Some(true), None] {
        assert!(report(enabled).contains("linux: available (requests accepted)"));
    }
}

/// Every state in which no build can start has a sentence for a person, and none of
/// them has another status than before: an update that nobody watches is taken back if
/// a module that was ok isn't ok after it.
#[test]
fn every_state_without_builds_has_a_sentence_and_keeps_its_status() {
    use crate::hosted::check::Check;
    let checked = |status: &str, broker_status, enabled| {
        let check = Check {
            status: status.into(),
            retry_after_ms: None,
            claims: None,
            broker_status,
        };
        let now = Instant::now();
        let mut cache = HealthCache::default();
        cache.update(Some(true), now);
        cache.account = Some(account_health(check, enabled));
        cache.answer(now, None)
    };
    let start = Instant::now();
    let fresh = HealthCache::default();
    let mut failing = HealthCache::default();
    for _ in 0..FAILURE_LIMIT {
        failing.update(Some(false), start);
    }
    let mut stalled = HealthCache::default();
    stalled.update(Some(true), start);
    let refused = |reason| fresh.answer(start, Some(reason));
    let (ok, degraded, not_ready) = (
        HealthStatus::Ok,
        HealthStatus::Degraded,
        HealthStatus::Failing,
    );
    let not_started = "Remote Builds isn't ready, so no build can start. \
                       If this stays so, run `ck module restart motor`";
    let no_check = "Remote Builds can't check your sign-in. Check your network. \
                    If this stays so, run `ck module restart motor`";
    let signed_out = "Builds need a CortexKit account. Sign in with `ck account login`";
    let no_broker = "The build servers can't be reached, so no new build can start. \
                     Check your network; Remote Builds keeps trying";
    for (state, answer, status, expected_summary, code, group) in [
        (
            "waits for settings",
            refused("waiting for settings from the daemon"),
            not_ready,
            not_started,
            "module_not_ready",
            "wait",
        ),
        (
            "storage held",
            refused("storage_lease_busy"),
            not_ready,
            not_started,
            "module_not_ready",
            "wait",
        ),
        (
            "first check",
            fresh.answer(start, None),
            ok,
            "Remote Builds is checking your sign-in. That takes less than a minute",
            "checking_sign_in",
            "wait",
        ),
        (
            "checks fail",
            failing.answer(start, None),
            degraded,
            no_check,
            "sign_in_unconfirmed",
            "sign_in",
        ),
        (
            "checks stopped",
            stalled.answer(start + STALE_AFTER, None),
            degraded,
            no_check,
            "sign_in_unconfirmed",
            "sign_in",
        ),
        (
            "signed out",
            checked("auth_required", None, None),
            ok,
            signed_out,
            "sign_in_required",
            "sign_in",
        ),
        (
            "the vault refused the program before checking sign-in",
            checked("not_found", None, None),
            ok,
            "Remote Builds doesn't have permission to use your CortexKit account. Check the Remote Builds installation.",
            "account_permission_missing",
            "permission",
        ),
        (
            "broker refusal does not establish sign-out",
            checked("ok", Some(403), None),
            ok,
            no_check,
            "sign_in_unconfirmed",
            "sign_in",
        ),
        (
            "invalid account reply",
            checked("invalid", None, None),
            ok,
            no_check,
            "sign_in_unconfirmed",
            "sign_in",
        ),
        (
            "vault locked",
            checked("vault_locked", None, None),
            ok,
            "No build can start, because the vault is locked since this computer started. \
             Run `ck auth unlock`",
            "vault_locked",
            "vault_locked",
        ),
        (
            "no account service",
            checked("transient", None, None),
            ok,
            "The account service can't be reached, so no new build can start. \
             Check your network; Remote Builds keeps trying",
            "account_unavailable",
            "connection",
        ),
        (
            "no broker",
            checked("ok", None, None),
            ok,
            no_broker,
            "build_service_unavailable",
            "connection",
        ),
        (
            "broker fault",
            checked("ok", Some(503), None),
            ok,
            no_broker,
            "build_service_unavailable",
            "connection",
        ),
        (
            "not enabled",
            checked("ok", Some(200), Some(false)),
            ok,
            "This account isn't enabled for Remote Builds. \
             To use another CortexKit account, run `ck account login`",
            "account_not_enabled",
            "permission",
        ),
        (
            "too old",
            checked("client_too_old", None, None),
            ok,
            "No build can start, because Remote Builds is too old for the build servers. \
             Run `ck upgrade`",
            "update_required",
            "update",
        ),
        (
            "clock",
            checked("clock_behind", Some(200), Some(true)),
            ok,
            "No build can start, because this computer's clock is behind. Set it to the right time",
            "clock_behind",
            "settings",
        ),
    ] {
        let mut wire = serde_json::to_value(&answer).unwrap();
        let report: HealthReport = serde_json::from_value(wire.clone()).unwrap();
        let facts = wire.as_object_mut().unwrap().remove("causes").unwrap();
        assert_eq!(facts, json!([{"code":code,"group":group}]), "{state}");
        let cause = serde_json::from_value(facts[0].clone()).unwrap();
        causes::list().allows(&cause).unwrap();
        // The envelope includes the operation; the report inside it does not.
        assert_eq!(wire["op"], "health.check", "{state}");
        let expected = serde_json::to_value(answer.report()).unwrap();
        assert_eq!(serde_json::to_value(&report).unwrap(), expected, "{state}");
        assert_eq!(
            wire,
            serde_json::to_value(HealthAnswer::new(report.clone())).unwrap(),
            "{state}"
        );
        let legacy: HealthAnswer = serde_json::from_value(wire).unwrap();
        assert!(legacy.causes().is_none());
        assert_eq!(
            serde_json::to_value(legacy.report()).unwrap(),
            expected,
            "{state}"
        );
        assert_eq!(report.status, status, "{state}");
        let summary = report
            .summary
            .unwrap_or_else(|| panic!("no sentence: {state}"));
        assert_eq!(summary, expected_summary, "{state}");
        // The service drops a sentence that breaks these rules.
        assert!(summary.chars().count() <= 200, "{state}: {summary}");
        assert!(!summary.contains(['{', '[', '\n']), "{state}: {summary}");
        let command = summary.find('`').map(|start| &summary[start..]);
        assert!(
            command.is_none_or(|command| {
                command.starts_with("`ck ")
                    && command.ends_with('`')
                    && command.matches('`').count() == 2
            }),
            "{state}: {summary}"
        );
        let metrics = report.metrics.unwrap();
        for platform in ["linux", "windows", "macos"] {
            assert_eq!(
                metrics["platforms"][platform]["status"], "unavailable",
                "{state}"
            );
        }
    }
    for enabled in [Some(true), None] {
        let working = checked("ok", Some(200), enabled);
        assert!(serde_json::to_value(&working)
            .unwrap()
            .get("causes")
            .is_none());
        assert_eq!(working.report().status, ok);
        assert!(working.report().summary.is_none());
    }
}
