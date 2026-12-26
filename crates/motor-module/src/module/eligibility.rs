use super::{capabilities, manifest, Managed};
use crate::{
    health_cache::{account_health, HealthCache, ACCOUNT_REFRESH_INTERVAL, SAMPLE_TIMEOUT},
    hosted::{
        account::{self, AccountIdentity},
        check,
    },
    storage::now_ms,
    vault::startup,
    AccountTokens, Config, Motor,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use subc_client_rs::ModuleHandle;
use tokio::{
    sync::watch,
    time::{self, Instant},
};

pub(super) const OPERATION: &str = "remote_builds.eligibility";
const VALIDITY_MS: u64 = account::ENABLED_VALIDITY.as_millis() as u64;

#[derive(Default)]
pub(super) struct Eligibility {
    revision: u64,
    eligible: Option<bool>,
    checked_at_ms: u64,
    account_ref: Option<String>,
}

impl Eligibility {
    fn update(&mut self, next: Self) -> bool {
        let changed = self.eligible != next.eligible || self.account_ref != next.account_ref;
        *self = next;
        changed
    }

    pub(super) fn reply(&self, revision: u64, now: u64) -> Value {
        let current = self.revision == revision;
        let checked_at_ms = if current { self.checked_at_ms } else { 0 };
        let valid_until_ms = checked_at_ms + VALIDITY_MS;
        let eligible = if current && now <= valid_until_ms {
            self.eligible
        } else {
            None
        };
        json!({
            "eligible": eligible,
            "checked_at_ms": checked_at_ms,
            "valid_until_ms": valid_until_ms,
            "account_ref": self.account_ref.as_ref().filter(|_| current),
        })
    }
}

pub(super) struct AccountSampler {
    pub(super) motor: Motor,
    pub(super) tokens: Option<Arc<AccountTokens>>,
    pub(super) config: Config,
    pub(super) health: Arc<Mutex<HealthCache>>,
    pub(super) eligibility: Arc<Mutex<Eligibility>>,
    pub(super) managed: Option<Arc<Managed>>,
    pub(super) module_handle: Arc<Mutex<Option<ModuleHandle>>>,
    pub(super) module_id: String,
}

impl AccountSampler {
    pub(super) async fn run(self) {
        let mut changes = self
            .tokens
            .as_ref()
            .map(|tokens| tokens.subscribe_identity());
        let mut interval = time::interval(ACCOUNT_REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            let refresh = tokio::select! {
                _ = interval.tick() => true,
                _ = account_changed(&mut changes) => false,
            };
            let started = changes.as_mut().map_or_else(Default::default, |changes| {
                changes.borrow_and_update().clone()
            });
            // Just after a start the check waits until the vault recognises
            // ck-motor. The next one is five minutes away, so let it finish.
            let starting = startup::left(
                self.tokens
                    .as_ref()
                    .and_then(|tokens| tokens.starting_until()),
            );
            let sample = time::timeout(
                SAMPLE_TIMEOUT + starting,
                check::sample(self.tokens.as_ref(), &self.config, refresh),
            )
            .await
            .ok();
            let checked_at_ms = now_ms();
            let identity = sample.as_ref().map_or(&started, |sample| &sample.identity);
            if let Some(changes) = &mut changes {
                if changes.borrow_and_update().revision != identity.revision {
                    changes.mark_changed();
                    continue;
                }
            }
            let account_ref = match identity.account.as_deref() {
                Some(account) => tokio::select! {
                    _ = account_changed(&mut changes) => {
                        changes.as_mut().unwrap().mark_changed();
                        continue;
                    }
                    salt = time::timeout(
                        SAMPLE_TIMEOUT + self.motor.hosted_salt().startup_left(),
                        self.motor.hosted_salt().get(),
                    ) => salt
                    .ok()
                    .and_then(Result::ok)
                    .map(|salt| account_ref(&salt, account)),
                },
                None => None,
            };

            let changed = {
                let current = changes.as_mut().map(|changes| changes.borrow_and_update());
                if current
                    .as_ref()
                    .is_some_and(|id| id.revision != identity.revision)
                {
                    // Keep the new identity pending; the old probe cannot
                    // publish even if the account switched back to the same id.
                    drop(current);
                    changes.as_mut().unwrap().mark_changed();
                    continue;
                }
                let changed = self.eligibility.lock().unwrap().update(Eligibility {
                    revision: identity.revision,
                    eligible: sample.as_ref().and_then(|sample| sample.eligible),
                    checked_at_ms,
                    account_ref,
                });
                let enabled = sample.as_ref().and_then(|sample| sample.eligible);
                if let Some(tokens) = &self.tokens {
                    tokens.note_enabled(identity.revision, enabled);
                }
                let mut health = self.health.lock().unwrap();
                health.update_account(sample.is_some(), Instant::now());
                health.account = sample.map(|sample| account_health(sample.check, enabled));
                changed
            };
            if changed {
                self.notify_catalog().await;
            }
        }
    }

    async fn notify_catalog(&self) {
        // Serialize with setting delivery so an eligibility notification cannot
        // overwrite a concurrent change to the capabilities.
        let _catalog = match &self.managed {
            Some(managed) => Some(managed.catalog.lock().await),
            None => None,
        };
        let handle = self.module_handle.lock().unwrap().clone();
        let Some(handle) = handle else { return };
        let applied = self.managed.as_ref().and_then(|managed| {
            managed
                .applied
                .lock()
                .unwrap()
                .as_ref()
                .map(|applied| applied.config.clone())
        });
        if let Err(error) = handle
            .catalog_update_with_capabilities(
                manifest(&self.module_id).provides,
                capabilities(applied.as_ref()),
            )
            .await
        {
            tracing::warn!(%error, "could not notify catalog watchers of an eligibility change");
        }
    }
}

async fn account_changed(changes: &mut Option<watch::Receiver<AccountIdentity>>) {
    match changes {
        Some(changes) => {
            let _ = changes.changed().await;
        }
        None => std::future::pending().await,
    }
}

fn account_ref(salt: &[u8; 32], account: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(salt);
    hash.update(account.as_bytes());
    hash.finalize()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests;
