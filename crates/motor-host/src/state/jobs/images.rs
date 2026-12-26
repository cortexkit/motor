//! Admission-time image pins and space promises, in the same journal transaction
//! as workspace growth, replay, memory and permits. No image IO occurs here.
use super::Ledger;
use crate::{
    claim_log::{ClaimError, RefusalCause},
    state::{Error, Host},
};
#[cfg(unix)]
use motor_vm_helper::images::Manifest;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Generation {
    #[cfg(unix)]
    pub manifest: Manifest,
    // Keep the journal shape readable without linking a helper on Windows.
    // The Windows service refuses to run with a helper-backed ledger.
    #[cfg(windows)]
    pub manifest: serde_json::Value,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub current: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub artifacts_ready: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleting: bool,
    /// The published files are gone. While `pending` is set as well, they are
    /// being made again from the staged files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
    /// The image that was current before the current one. Its staged files are
    /// kept, so that it can be published again if the current one is bad.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub previous: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recovery_holders: BTreeMap<String, String>,
}

pub(super) fn next_generation(ledger: &Ledger) -> Result<Option<String>, ClaimError> {
    let current = ledger
        .images
        .iter()
        .find(|(_, g)| g.current && !g.pending && !g.deleting)
        .map(|(id, _)| id.clone());
    if current.is_none() && !ledger.images.is_empty() {
        return Err(RefusalCause::Storage.into());
    }
    Ok(current)
}

pub(super) fn reserve_account(ledger: &mut Ledger, job: &str) {
    let job = &ledger.executions[job];
    if let Some(id) = &job.image_generation {
        ledger
            .images
            .get_mut(id)
            .unwrap()
            .accounts
            .entry(job.claims.sub.clone())
            .or_insert(false);
    }
}

#[cfg(unix)]
pub(super) fn reserved_bytes(ledger: &Ledger) -> Option<u64> {
    ledger.images.values().try_fold(0u64, |total, generation| {
        let bytes = if generation.pending && !generation.artifacts_ready {
            generation
                .manifest
                .publication_bytes(generation.accounts.len())?
        } else {
            generation.manifest.toolchain.bytes.checked_mul(
                generation
                    .accounts
                    .values()
                    .filter(|ready| !**ready)
                    .count() as u64,
            )?
        };
        total.checked_add(bytes)
    })
}

fn held(ledger: &Ledger, id: &str) -> bool {
    ledger
        .executions
        .values()
        .any(|e| !e.ended && e.image_generation.as_deref() == Some(id))
        || !ledger.images[id].recovery_holders.is_empty()
}

impl Host {
    /// Reserve the entire publication before the helper performs any image work.
    /// An interrupted publication remains pending and cannot be assigned.
    ///
    /// An image that was current before can be published again under its name if
    /// its content is the same. One whose files are still there does not become
    /// pending, because jobs may be using it.
    #[cfg(unix)]
    pub fn begin_image_publication(
        &mut self,
        id: &str,
        manifest: Manifest,
        now_ms: u64,
    ) -> anyhow::Result<()> {
        motor_vm_helper::images::validate_generation(id)?;
        manifest.validate()?;
        anyhow::ensure!(
            matches!(self.settings, crate::config::HostSettings::PerJob(_)),
            "image publication requires per-job mode"
        );
        if let Some(previous) = self.snapshot.per_job.images.get(id) {
            anyhow::ensure!(!previous.current, "generation is already current");
            anyhow::ensure!(
                !previous.deleting,
                "generation is being deleted; retry in a few seconds"
            );
            anyhow::ensure!(
                previous.manifest == manifest,
                "generation identity already used for another content"
            );
        }
        anyhow::ensure!(
            !self
                .snapshot
                .per_job
                .images
                .iter()
                .any(|(other, g)| other != id && g.pending),
            "another image publication is pending"
        );
        let mut next = self.snapshot.clone();
        let generation = next.per_job.images.entry(id.into()).or_insert(Generation {
            manifest,
            current: false,
            pending: true,
            artifacts_ready: false,
            deleting: false,
            removed: false,
            previous: false,
            accounts: BTreeMap::new(),
            recovery_holders: BTreeMap::new(),
        });
        if generation.removed && !generation.pending {
            generation.pending = true;
            generation.artifacts_ready = false;
        }
        for disk in next.per_job.disks.values().filter(|d| !d.deleted) {
            generation.accounts.entry(disk.sub.clone()).or_insert(false);
        }
        self.reserve_storage(&mut next, "", now_ms)
            .map_err(|e| anyhow::anyhow!("publication storage reservation: {}", e.error))?;
        self.save(next)?;
        Ok(())
    }

    pub fn image_account_ready(&mut self, id: &str, account: &str) -> anyhow::Result<()> {
        let mut next = self.snapshot.clone();
        let generation = next
            .per_job
            .images
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("unknown generation"))?;
        anyhow::ensure!(!generation.deleting, "generation being deleted");
        let ready = generation
            .accounts
            .get_mut(account)
            .ok_or_else(|| anyhow::anyhow!("account copy has no reservation"))?;
        *ready = true;
        self.save(next)?;
        Ok(())
    }

    /// Notes an account's copy made by a publication. A job that ended during
    /// the copy can have dropped its reservation; the copy is there all the same.
    pub fn image_account_published(&mut self, id: &str, account: &str) -> anyhow::Result<()> {
        let mut next = self.snapshot.clone();
        let generation = next
            .per_job
            .images
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("unknown generation"))?;
        anyhow::ensure!(!generation.deleting, "generation being deleted");
        generation.accounts.insert(account.into(), true);
        self.save(next)?;
        Ok(())
    }

    pub fn image_artifacts_ready(&mut self, id: &str) -> anyhow::Result<()> {
        let mut next = self.snapshot.clone();
        let generation = next
            .per_job
            .images
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("unknown generation"))?;
        anyhow::ensure!(
            generation.pending && !generation.deleting,
            "generation not publishing"
        );
        generation.artifacts_ready = true;
        self.save(next)?;
        Ok(())
    }

    pub fn finish_image_publication(&mut self, id: &str) -> anyhow::Result<()> {
        let generation = self
            .snapshot
            .per_job
            .images
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("unknown generation"))?;
        anyhow::ensure!(
            (generation.pending || !(generation.removed || generation.current))
                && generation.artifacts_ready
                && !generation.deleting
                && generation.accounts.values().all(|ready| *ready),
            "publication is incomplete"
        );
        anyhow::ensure!(
            self.snapshot
                .per_job
                .disks
                .values()
                .filter(|d| !d.deleted)
                .all(|d| generation.accounts.contains_key(&d.sub)),
            "publication must copy newly admitted accounts"
        );
        let mut next = self.snapshot.clone();
        for (key, generation) in next.per_job.images.iter_mut() {
            generation.previous = generation.current && key != id;
            generation.current = key == id;
            if key == id {
                generation.pending = false;
                generation.removed = false;
            }
        }
        self.save(next)?;
        Ok(())
    }

    /// Fence GC durably, before asking the helper to remove files. A restart
    /// retries this intent; it never makes a partially deleted image current.
    pub fn begin_image_gc(&mut self, id: &str) -> anyhow::Result<()> {
        let generation = self
            .snapshot
            .per_job
            .images
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("unknown generation"))?;
        anyhow::ensure!(
            !generation.current
                && !generation.pending
                && !generation.removed
                && !held(&self.snapshot.per_job, id),
            "generation still referenced or removed"
        );
        let mut next = self.snapshot.clone();
        next.per_job.images.get_mut(id).unwrap().deleting = true;
        self.save(next)?;
        Ok(())
    }

    pub fn finish_image_gc(&mut self, id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.snapshot
                .per_job
                .images
                .get(id)
                .is_some_and(|g| g.deleting && !g.current && !g.pending)
                && !held(&self.snapshot.per_job, id),
            "generation not fenced for deletion"
        );
        let mut next = self.snapshot.clone();
        let generation = next.per_job.images.get_mut(id).unwrap();
        generation.accounts.clear();
        generation.removed = true;
        generation.deleting = false;
        self.save(next)?;
        Ok(())
    }

    /// Call only after the helper has confirmed that publication work is gone.
    pub fn abort_image_publication(&mut self, id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.snapshot
                .per_job
                .images
                .get(id)
                .is_some_and(|g| g.pending && !g.current)
                && !held(&self.snapshot.per_job, id),
            "publication is referenced"
        );
        let mut next = self.snapshot.clone();
        let generation = next.per_job.images.get_mut(id).unwrap();
        if generation.removed {
            // It was published before: its name stays bound to its content.
            generation.pending = false;
            generation.artifacts_ready = true;
            generation.accounts.clear();
        } else {
            next.per_job.images.remove(id);
        }
        self.save(next)?;
        Ok(())
    }

    pub fn reserve_recovery_image(
        &mut self,
        job: &str,
        account: &str,
        now_ms: u64,
    ) -> anyhow::Result<String> {
        if let Some((id, _)) = self
            .snapshot
            .per_job
            .images
            .iter()
            .find(|(_, g)| g.recovery_holders.contains_key(job))
        {
            return Ok(id.clone());
        }
        let id = next_generation(&self.snapshot.per_job)
            .map_err(|e| anyhow::anyhow!("recovery image: {}", e.error))?
            .ok_or_else(|| anyhow::anyhow!("no current image"))?;
        let mut next = self.snapshot.clone();
        let generation = next.per_job.images.get_mut(&id).unwrap();
        generation
            .recovery_holders
            .insert(job.into(), account.into());
        generation.accounts.entry(account.into()).or_insert(false);
        self.reserve_storage(&mut next, "", now_ms)
            .map_err(|e| anyhow::anyhow!("recovery storage: {}", e.error))?;
        self.save(next)?;
        Ok(id)
    }

    pub fn release_image_holder(&mut self, job: &str) -> Result<(), Error> {
        if self
            .snapshot
            .per_job
            .executions
            .get(job)
            .is_some_and(|e| !e.ended)
        {
            return Err(Error::Refused(crate::state::Refusal::InternalFailure));
        }
        // Which accounts' copies of each generation unfinished jobs still use,
        // read once rather than once per account and generation.
        let in_use: std::collections::BTreeSet<(&str, &str)> = self
            .snapshot
            .per_job
            .executions
            .open()
            .map(|(_, e)| e)
            .filter(|e| !e.ended)
            .filter_map(|e| Some((e.image_generation.as_deref()?, e.claims.sub.as_str())))
            .collect();
        // This job stops holding any generation for recovery, and a
        // generation drops every account copy that is not ready and that no
        // other holder or unfinished job still uses.
        let mut changes = Vec::new();
        for (id, generation) in &self.snapshot.per_job.images {
            let held = generation.recovery_holders.contains_key(job);
            let unused: Vec<String> = if generation.pending {
                Vec::new()
            } else {
                generation
                    .accounts
                    .iter()
                    .filter(|(account, ready)| {
                        !**ready
                            && !generation
                                .recovery_holders
                                .iter()
                                .any(|(holder, a)| holder != job && a == *account)
                            && !in_use.contains(&(id.as_str(), account.as_str()))
                    })
                    .map(|(account, _)| account.clone())
                    .collect()
            };
            if held || !unused.is_empty() {
                changes.push((id.clone(), unused));
            }
        }
        // Releasing a job that holds nothing is common, for example when a
        // restarted host releases every finished job again. It writes nothing.
        if changes.is_empty() {
            return Ok(());
        }
        let mut next = self.snapshot.clone();
        for (id, unused) in changes {
            let generation = next.per_job.images.get_mut(&id).expect("listed generation");
            generation.recovery_holders.remove(job);
            for account in unused {
                generation.accounts.remove(&account);
            }
        }
        self.save(next)
    }
}
