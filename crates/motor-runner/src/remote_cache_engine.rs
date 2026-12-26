use super::*;
use motor_protocol::{RemoteCacheHealth, RemoteCacheState, RemoteCacheToolHealth};

impl Config {
    pub(super) fn tenant_cache_grant(&self, job: Uuid, account: Option<&str>) -> Option<String> {
        let account = account?;
        #[cfg(target_os = "linux")]
        let allowed = self.tenant_vm
            && !self.per_job
            && !self.boat_profile
            && self
                .unit_remote_cache()
                .is_some_and(|(generation, _)| {
                    generation.tenant == account && generation.write_key.is_some()
                })
            && self
                .remote_cache_runtime
                .as_ref()
                .is_some_and(|runtime| !runtime.gateway.job_write_blocked());
        #[cfg(not(target_os = "linux"))]
        let allowed = {
            let _ = account;
            false
        };
        if !allowed {
            tracing::warn!(job_id = %job, "job cache writes unavailable; admitting read-only (requires tenant mode, a matching active write key and no write block)");
        }
        allowed.then(|| account.to_owned())
    }
}

impl Runner {
    pub(crate) async fn remote_cache_create_only_probe(
        &self,
        account: &str,
    ) -> motor_protocol::CreateOnlyProbeReport {
        #[cfg(unix)]
        if self.core.config.tenant_vm && !self.core.config.boat_profile {
            if let Some(runtime) = &self.core.config.remote_cache_runtime {
                return runtime.gateway.create_only_probe(account).await;
            }
        }
        let _ = account;
        motor_protocol::CreateOnlyProbeReport::refused(
            motor_protocol::CreateOnlyProbeDetail::RemoteCacheUnavailable,
        )
    }

    pub(crate) async fn set_remote_cache_write_block(&self, blocked: bool) {
        #[cfg(unix)]
        if let Some(runtime) = &self.core.config.remote_cache_runtime {
            runtime.gateway.set_job_write_block(blocked).await;
        }
        #[cfg(not(unix))]
        let _ = blocked;
    }

    #[cfg(unix)]
    pub(super) fn start_remote_cache(&self) {
        let Some(runtime) = &self.core.config.remote_cache_runtime else {
            return;
        };
        let mut last_reason = None;
        let mut report = move |reread: crate::remote_cache::provisioning::Reread| {
            let reason = crate::remote_cache::runtime::reason(&reread.status);
            if reason != last_reason {
                if let Some(reason) = &reason {
                    tracing::warn!(%reason, "remote cache unavailable; serving uncached");
                }
                last_reason = reason;
            }
        };
        report(runtime.watch.reread());
        let watch = runtime.watch.clone();
        runtime
            .handle
            .spawn(watch.run(Duration::from_secs(1), Duration::from_secs(10), report));
    }

    pub(super) fn remote_cache_health(&self) -> RemoteCacheHealth {
        snapshot(&self.core.config)
    }
}

pub(super) fn snapshot(config: &Config) -> RemoteCacheHealth {
    let mut result = RemoteCacheHealth {
        state: RemoteCacheState::Off,
        reason: None,
        sccache: RemoteCacheToolHealth::default(),
        ccache: RemoteCacheToolHealth::default(),
        repositories: BTreeMap::new(),
        repositories_omitted: 0,
    };
    if config.remote_cache {
        result.state = RemoteCacheState::CacheUnavailable;
        result.reason = config
            .remote_cache_error
            .clone()
            .or(Some("unsupported runner backend".into()));
        #[cfg(unix)]
        if let Some(runtime) = &config.remote_cache_runtime {
            use crate::remote_cache::gateway::Tool;
            result.sccache = tool_health(runtime.gateway.stats(Tool::Sccache));
            result.ccache = tool_health(runtime.gateway.stats(Tool::Ccache));
            let status = runtime.watch.status();
            result.reason = crate::remote_cache::runtime::reason(&status);
            if runtime.watch.enabled_setting() == Some(false) {
                result.state = RemoteCacheState::Off;
                result.reason = None;
            } else if result.reason.is_none() {
                result.reason = runtime.fault.lock().unwrap().clone();
                let open = [
                    runtime.gateway.read_breaker_open_until(),
                    runtime.gateway.write_breaker_open_until(),
                ]
                .into_iter()
                .flatten()
                .any(|until| tokio::time::Instant::now() < until);
                if open {
                    result.reason = Some("upstream breaker open".into());
                }
                if result.reason.is_none() {
                    result.state = RemoteCacheState::Available;
                }
            }
        }
    }
    result
}

#[cfg(unix)]
fn tool_health(stats: crate::remote_cache::gateway::ToolStats) -> RemoteCacheToolHealth {
    RemoteCacheToolHealth {
        hits: stats.hits,
        probes: stats.probes,
        misses: stats.misses,
        breaker_open: stats.breaker_open,
        errors: stats.errors,
        refusals: motor_protocol::RemoteCacheRefusals {
            read: stats.read_refusals,
            write: stats.write_refusals,
        },
        p95_ms: stats.p95_ms,
    }
}
