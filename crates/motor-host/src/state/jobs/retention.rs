//! Which records of finished jobs the host no longer needs.
//!
//! The lease and billing record of a finished job go first (see
//! `Host::prune_retention`). Its execution is looked up in more places, so it
//! may go only once none of them can ask for it again. After it go the job's
//! lifecycle event cursor (its `vms` record) and, once no execution names it,
//! the record of the deleted checkout disk it ran on.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// How much one execution tells about the checkout disk it ran on: whether it
/// shows that a runner used the disk and finished, and then how recent it is.
type DiskUse<'a> = (bool, Option<u64>, &'a str);

/// How many records one pass deleted.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Forgotten {
    pub executions: usize,
    pub vms: usize,
    pub disks: usize,
}

impl Host {
    /// Up to `limit` jobs, in key order and past `after`, whose execution can
    /// be deleted. `released` names the jobs whose image, account copy and
    /// spool this process has released.
    ///
    /// This reads every execution, so call it from a paced pass and never on
    /// every tick.
    pub(crate) fn forgettable_executions(
        &self,
        after: Option<&str>,
        limit: usize,
        released: &BTreeSet<String>,
    ) -> Vec<String> {
        let snapshot = &self.snapshot;
        let ledger = &snapshot.per_job;
        let mut needed: BTreeSet<&str> = self
            .connections
            .iter()
            .map(|connection| connection.job.as_str())
            .collect();
        for generation in ledger.images.values() {
            needed.extend(generation.recovery_holders.keys().map(String::as_str));
        }
        // Recovering a disk takes its memory size from the job that last
        // booted on it, and first releases every earlier job's hold on it.
        let mut recovering: BTreeSet<&str> = BTreeSet::new();
        let mut last_use: BTreeMap<&str, Option<DiskUse>> = BTreeMap::new();
        for (id, disk) in &ledger.disks {
            needed.extend(disk.attached_job.as_deref());
            needed.extend(disk.queue.iter().map(String::as_str));
            if disk.quarantined || disk.recovery.is_some() {
                recovering.insert(id);
            }
            if !disk.deleted {
                last_use.insert(id, None);
            }
        }
        // Only its executions show that a checkout disk was ever used. Without
        // one, the next job on the disk would treat it as empty and copy
        // another checkout over it, and no new checkout would start as a copy
        // of it. So each disk keeps one: the latest that satisfies both.
        for (job, execution) in &ledger.executions {
            if !execution.boot_started {
                continue;
            }
            if let Some(last) = last_use.get_mut(execution.disk_id.as_str()) {
                *last = (*last).max(Some((
                    execution.runner_hello && execution.ended,
                    execution.boot_started_at_ms,
                    job,
                )));
            }
        }
        needed.extend(last_use.into_values().flatten().map(|(_, _, job)| job));
        ledger
            .executions
            .iter()
            .filter(|(job, execution)| {
                after.is_none_or(|after| job.as_str() > after)
                    && !crate::state::Record::is_open(*execution)
                    && execution.usage_ended_at_ms().is_some()
                    && !snapshot.leases.contains_key(job)
                    && !snapshot.billing.contains_key(job)
                    && !snapshot.zero_usage.contains_key(job)
                    && !snapshot.pending_cancels.contains_key(job)
                    && !snapshot.revocations.contains_key(job)
                    && !needed.contains(job.as_str())
                    && !recovering.contains(execution.disk_id.as_str())
                    && released.contains(*job)
            })
            .map(|(job, _)| job.clone())
            .take(limit)
            .collect()
    }

    /// Deletes these executions, and up to `limit` each of the event cursors
    /// and disk records that finished jobs left, in one save. The executions'
    /// replay files must be gone: nothing can find those without the
    /// execution. `reading_events` names the jobs whose lifecycle events a
    /// worker still reads.
    pub(crate) fn forget_finished(
        &mut self,
        jobs: &[String],
        limit: usize,
        reading_events: &BTreeSet<String>,
    ) -> Result<Forgotten, Error> {
        let mut next = self.snapshot.clone();
        for job in jobs {
            next.per_job.executions.remove(job);
        }
        let vms = self.forgettable_vms(&next, limit, reading_events);
        let disks = self.forgettable_disks(&next, limit);
        for job in &vms {
            next.vms.remove(job);
        }
        for id in &disks {
            next.per_job.disks.remove(id);
        }
        let forgotten = Forgotten {
            executions: jobs.len(),
            vms: vms.len(),
            disks: disks.len(),
        };
        if forgotten != Forgotten::default() {
            self.save(next)?;
        }
        Ok(forgotten)
    }

    /// A job VM's record only says which lifecycle events the host has seen,
    /// so that a reconnect does not count them twice. Its events end with the
    /// VM.
    fn forgettable_vms(
        &self,
        snapshot: &crate::state::Snapshot,
        limit: usize,
        reading_events: &BTreeSet<String>,
    ) -> Vec<String> {
        snapshot
            .vms
            .iter()
            .filter(|(id, vm)| {
                vm.initialized_generation.is_none()
                    && uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == **id)
                    && !snapshot.leases.contains_key(id)
                    && snapshot
                        .per_job
                        .executions
                        .get(id)
                        .is_none_or(|execution| execution.ended)
                    && !reading_events.contains(*id)
            })
            .map(|(id, _)| id.clone())
            .take(limit)
            .collect()
    }

    /// The record of a disk whose files are deleted answers for the jobs that
    /// ran on it, for a copy still being made from it, and for the pending
    /// removal of its closed account.
    fn forgettable_disks(&self, snapshot: &crate::state::Snapshot, limit: usize) -> Vec<String> {
        let ledger = &snapshot.per_job;
        let mut needed: BTreeSet<&str> = ledger
            .executions
            .values()
            .map(|execution| execution.disk_id.as_str())
            .collect();
        needed.extend(
            ledger
                .disks
                .values()
                .filter(|disk| !disk.deleted)
                .filter_map(|disk| disk.forked_from.as_deref()),
        );
        ledger
            .disks
            .iter()
            .filter(|(id, disk)| {
                // Not pending also means that no deletion is left to retry.
                !disk.workspace_deletion_pending()
                    && disk.workspace_deletion_idle()
                    && !disk.quarantined
                    && !needed.contains(id.as_str())
                    && !self.fork_holds.contains_key(*id)
                    && snapshot
                        .closed
                        .get(&disk.sub)
                        .is_none_or(|closed| closed.removed_ms.is_some())
            })
            .map(|(id, _)| id.clone())
            .take(limit)
            .collect()
    }

    /// Drops the in-memory activity state of ended jobs' VMs.
    pub(crate) fn unload_finished_vms(&mut self) {
        let executions = &self.snapshot.per_job.executions;
        let connections = &self.connections;
        self.live.retain(|id, _| {
            executions.get(id).is_none_or(|execution| !execution.ended)
                || connections.iter().any(|connection| connection.job == *id)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Snapshot;
    use serde_json::json;

    const JOB: &str = "00000000-0000-7000-8000-000000000001";
    const NEWER: &str = "00000000-0000-7000-8000-000000000002";
    const SUB: &str = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV";

    struct Journal;
    impl crate::journal::Journal for Journal {
        fn store(&mut self, _: &Snapshot) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn claims(job: &str) -> Claims {
        Claims {
            cache_write: None,
            iss: motor_lease::ISSUER.into(),
            aud: "host".into(),
            jti: job.into(),
            sub: SUB.into(),
            purpose: Purpose::Run,
            iat: 1,
            exp: 300,
            vcpus: 1,
            mem_mib: 100,
            mem_burst_mib: None,
            platform: "linux-x64".into(),
            net: false,
            max_s: 30,
            workspace_key_hash: Some(motor_lease::base64url(&[5; 32])),
            placement: motor_lease::Placement {
                host: "host".into(),
                vm: None,
            },
            cnf: motor_lease::Confirmation {
                jkt: motor_lease::base64url(&[1; 32]),
            },
        }
    }

    /// A finished execution whose lease and billing record are gone.
    fn finished(job: &str, booted_at_ms: u64) -> Execution {
        serde_json::from_value(json!({
            "claims": claims(job), "disk_id": "disk", "memory_debit_mib": 1,
            "guest_ram_mib": 1, "boot_started": true, "boot_started_at_ms": booted_at_ms,
            "runner_hello": true, "ended": true, "replay_completion": "quarantined",
            "usage_accepted_at_ms": 1,
            "evidence": {"exit": {"job_id": job, "oom_kill": 0}, "acknowledged": true}
        }))
        .unwrap()
    }

    fn disk(deleted: bool) -> WorkspaceDisk {
        serde_json::from_value(json!({
            "sub": SUB, "workspace_key_hash": "key", "queue": [], "attached_job": null,
            "quarantined": false, "deleted": deleted
        }))
        .unwrap()
    }

    fn host() -> Host {
        let mut snapshot = Snapshot::default();
        snapshot
            .per_job
            .executions
            .insert(JOB.into(), finished(JOB, 10));
        snapshot.per_job.disks.insert("disk".into(), disk(true));
        Host::new(
            HostSettings::Sandbox { vcpu_ceiling: 1 },
            snapshot,
            Box::new(Journal),
        )
    }

    fn forgettable(host: &Host) -> Vec<String> {
        host.forgettable_executions(None, 10, &[JOB, NEWER].map(String::from).into())
    }

    #[test]
    fn an_execution_that_something_still_needs_is_kept() {
        assert_eq!(forgettable(&host()), [JOB]);
        type Change = fn(&mut Host);
        fn job(host: &mut Host) -> &mut Execution {
            host.snapshot.per_job.executions.get_mut(JOB).unwrap()
        }
        fn its_disk(host: &mut Host) -> &mut WorkspaceDisk {
            host.snapshot.per_job.disks.get_mut("disk").unwrap()
        }
        let keep: &[(&str, Change)] = &[
            ("still running", |h| job(h).ended = false),
            ("replay open", |h| job(h).replay_completion = None),
            ("exit receipt not acknowledged", |h| {
                job(h).evidence.as_mut().unwrap().acknowledged = false;
            }),
            ("exit receipt after the wait for it", |h| {
                job(h).evidence.as_mut().unwrap().evidence_expired = true;
            }),
            ("usage report still open", |h| {
                job(h).usage_accepted_at_ms = None;
            }),
            ("lease", |h| {
                let lease = json!({
                    "claims": claims(JOB), "tenant": JOB, "state": "Ended", "delivered": true,
                    "replacing": false, "started_at_ms": 1, "ended_at_ms": 1, "highest_seq": 0,
                    "refusal": null
                });
                let lease = serde_json::from_value(lease).unwrap();
                h.snapshot.leases.insert(JOB.into(), lease);
            }),
            ("billing record", |h| {
                h.snapshot.billing.insert(JOB.into(), Default::default());
            }),
            ("no-start report", |h| {
                let usage = json!({
                    "job_id": JOB, "vcpus": 1, "started_at_ms": 1, "ended_at_ms": 1,
                    "mem_peak_mib": null, "egress_bytes": null, "outcome": "cancelled"
                });
                let usage = serde_json::from_value(usage).unwrap();
                h.snapshot.zero_usage.insert(JOB.into(), usage);
            }),
            ("pending cancel", |h| {
                h.snapshot.pending_cancels.insert(JOB.into(), JOB.into());
            }),
            ("revocation tombstone", |h| {
                let fence = crate::state::Revocation {
                    until_ms: 1,
                    listed: true,
                };
                h.snapshot.revocations.insert(JOB.into(), fence);
            }),
            ("attached to a disk", |h| {
                its_disk(h).attached_job = Some(JOB.into());
            }),
            ("queued on a disk", |h| its_disk(h).queue.push(JOB.into())),
            ("its disk is quarantined", |h| {
                its_disk(h).quarantined = true;
            }),
            ("its disk is in recovery", |h| {
                let recovery = json!({
                    "id": NEWER, "memory_debit_mib": 1, "guest_ram_mib": 1,
                    "started_at_ms": null, "phase": "reserved"
                });
                its_disk(h).recovery = Some(serde_json::from_value(recovery).unwrap());
            }),
            ("only trace of its disk's use", |h| {
                its_disk(h).deleted = false;
            }),
            ("holds an image generation", |h| {
                let artifact = json!({"bytes": 4096, "sha256": "a".repeat(64)});
                let generation = json!({
                    "manifest": {
                        "kernel": artifact, "rootfs": artifact, "toolchain": artifact,
                        "hello": {}, "guest_init": {}
                    },
                    "recovery_holders": {JOB: SUB}
                });
                let generation = serde_json::from_value(generation).unwrap();
                h.snapshot.per_job.images.insert("gen".into(), generation);
            }),
            ("a caller is connected", |h| {
                h.connections.push(Connection {
                    id: 1,
                    job: JOB.into(),
                    purpose: Purpose::Attach,
                    updates: tokio::sync::watch::channel(ConnectionState::Ready).0,
                });
            }),
        ];
        for (reason, change) in keep {
            let mut host = host();
            change(&mut host);
            assert_eq!(forgettable(&host), [""; 0], "{reason}");
        }
        let released = BTreeSet::new();
        assert_eq!(
            host().forgettable_executions(None, 10, &released),
            [""; 0],
            "resources not released"
        );
    }

    #[test]
    fn a_disk_keeps_the_latest_execution_that_finished_on_it() {
        let mut host = host();
        host.snapshot
            .per_job
            .disks
            .insert("disk".into(), disk(false));
        // A job that is still running cannot stand in for one that finished:
        // it may yet leave the disk unusable as the source of a copy.
        let mut newer = finished(NEWER, 20);
        newer.ended = false;
        let executions = &mut host.snapshot.per_job.executions;
        executions.insert(NEWER.into(), newer);
        assert_eq!(forgettable(&host), [""; 0]);

        let executions = &mut host.snapshot.per_job.executions;
        executions.get_mut(NEWER).unwrap().ended = true;
        assert_eq!(forgettable(&host), [JOB]);
        host.forget_finished(&[JOB.into()], 10, &BTreeSet::new())
            .unwrap();
        let next = "00000000-0000-7000-8000-000000000003";
        let mut waiting = finished(next, 30);
        waiting.boot_started = false;
        waiting.ended = false;
        let executions = &mut host.snapshot.per_job.executions;
        executions.insert(next.into(), waiting);
        assert!(
            !host.job_workspace_is_new(next),
            "the next job must not take a used disk for an empty one"
        );
    }

    #[test]
    fn an_unused_disk_goes_only_if_nothing_needs_it() {
        const LAST_USE: u64 = 1_000;
        let due = LAST_USE + super::storage::UNUSED_DISK_MS;
        fn its_disk(host: &mut Host) -> &mut WorkspaceDisk {
            host.snapshot.per_job.disks.get_mut("disk").unwrap()
        }
        let unused_host = || {
            let mut host = host();
            let mut disk = disk(false);
            disk.storage = Some(super::storage::Disk::new(1024, LAST_USE));
            host.snapshot.per_job.disks.insert("disk".into(), disk);
            host
        };
        assert_eq!(unused_host().unused_disks(due - 1), [""; 0]);
        assert_eq!(unused_host().unused_disks(due), ["disk"]);
        type Change = fn(&mut Host);
        let keep: &[(&str, Change)] = &[
            ("attached", |h| its_disk(h).attached_job = Some(JOB.into())),
            ("queued for", |h| its_disk(h).queue.push(JOB.into())),
            ("quarantined", |h| its_disk(h).quarantined = true),
            ("in recovery", |h| {
                let recovery = json!({
                    "id": NEWER, "memory_debit_mib": 1, "guest_ram_mib": 1,
                    "started_at_ms": null, "phase": "reserved"
                });
                its_disk(h).recovery = Some(serde_json::from_value(recovery).unwrap());
            }),
            ("its job has not ended", |h| {
                let executions = &mut h.snapshot.per_job.executions;
                executions.get_mut(JOB).unwrap().ended = false;
            }),
            ("a copy is being made from it", |h| {
                h.fork_holds.insert("disk".into(), Default::default());
            }),
            ("deleted already", |h| its_disk(h).deleted = true),
            ("goes with its closed account", |h| {
                its_disk(h).storage.as_mut().unwrap().closure_deletion = true;
            }),
            ("last use unknown", |h| its_disk(h).storage = None),
        ];
        for (reason, change) in keep {
            let mut host = unused_host();
            change(&mut host);
            assert_eq!(host.unused_disks(due), [""; 0], "{reason}");
            // It can have come into use after the list was made.
            let begun = host.begin_unused_workspace_deletion("disk", due).unwrap();
            assert!(begun.is_none(), "{reason}");
        }
    }

    fn forget(host: &mut Host, jobs: &[&str]) -> (usize, usize) {
        let jobs: Vec<String> = jobs.iter().map(|job| (*job).into()).collect();
        let forgotten = host.forget_finished(&jobs, 10, &BTreeSet::new()).unwrap();
        (forgotten.vms, forgotten.disks)
    }

    #[test]
    fn a_finished_jobs_event_cursor_goes_and_every_other_vm_record_stays() {
        fn host_with_vm(id: &str) -> Host {
            let mut host = host();
            host.snapshot.vms.insert(
                id.into(),
                crate::state::Vm {
                    event_seq: 4,
                    ..Default::default()
                },
            );
            host
        }
        assert_eq!(forget(&mut host_with_vm(JOB), &[]).0, 1);
        assert_eq!(forget(&mut host_with_vm(NEWER), &[]).0, 1, "no execution");
        let sandbox = crate::state::SANDBOX_KEY;
        assert_eq!(forget(&mut host_with_vm(sandbox), &[]).0, 0, "sandbox");
        type Change = fn(&mut Host);
        let keep: &[(&str, Change)] = &[
            ("running", |h| {
                let executions = &mut h.snapshot.per_job.executions;
                executions.get_mut(JOB).unwrap().ended = false;
            }),
            ("initialized runner", |h| {
                h.snapshot.vms.get_mut(JOB).unwrap().initialized_generation = Some(1);
            }),
            ("lease", |h| {
                let lease = json!({
                    "claims": claims(JOB), "tenant": JOB, "state": "Ended", "delivered": true,
                    "replacing": false, "started_at_ms": 1, "ended_at_ms": 1, "highest_seq": 0,
                    "refusal": null
                });
                let lease = serde_json::from_value(lease).unwrap();
                h.snapshot.leases.insert(JOB.into(), lease);
            }),
        ];
        for (reason, change) in keep {
            let mut host = host_with_vm(JOB);
            change(&mut host);
            assert_eq!(forget(&mut host, &[]).0, 0, "{reason}");
            assert!(host.snapshot.vms.contains_key(JOB), "{reason}");
        }
        let mut host = host_with_vm(JOB);
        let reading = [JOB.to_owned()].into();
        assert_eq!(host.forget_finished(&[], 10, &reading).unwrap().vms, 0);
    }

    #[test]
    fn a_deleted_disks_record_goes_with_the_last_execution_that_names_it() {
        assert_eq!(forget(&mut host(), &[]).1, 0, "named by an execution");
        let mut gone = host();
        assert_eq!(forget(&mut gone, &[JOB]).1, 1);
        assert!(gone.snapshot.per_job.disks.is_empty());

        type Change = fn(&mut Host);
        fn its_disk(host: &mut Host) -> &mut WorkspaceDisk {
            host.snapshot.per_job.disks.get_mut("disk").unwrap()
        }
        let keep: &[(&str, Change)] = &[
            ("not deleted", |h| its_disk(h).deleted = false),
            ("deletion to retry", |h| {
                let mut storage = storage::Disk::new(1, 1);
                storage.evicting = true;
                its_disk(h).storage = Some(storage);
            }),
            ("attached", |h| {
                its_disk(h).attached_job = Some(NEWER.into());
            }),
            ("queued on", |h| its_disk(h).queue.push(NEWER.into())),
            ("quarantined", |h| its_disk(h).quarantined = true),
            ("in recovery", |h| {
                let recovery = json!({
                    "id": NEWER, "memory_debit_mib": 1, "guest_ram_mib": 1,
                    "started_at_ms": null, "phase": "deleting"
                });
                its_disk(h).recovery = Some(serde_json::from_value(recovery).unwrap());
            }),
            ("being copied", |h| {
                h.fork_holds.insert("disk".into(), Default::default());
            }),
            ("source of a live disk", |h| {
                let mut copy = disk(false);
                copy.forked_from = Some("disk".into());
                h.snapshot.per_job.disks.insert("copy".into(), copy);
            }),
            ("its account's removal is pending", |h| {
                let closed = crate::closure::ClosedTenant {
                    sub: SUB.into(),
                    ..Default::default()
                };
                h.snapshot.closed.insert(SUB.into(), closed);
            }),
        ];
        for (reason, change) in keep {
            let mut host = host();
            change(&mut host);
            assert_eq!(forget(&mut host, &[JOB]).1, 0, "{reason}");
            assert!(host.snapshot.per_job.disks.contains_key("disk"), "{reason}");
        }
    }

    #[test]
    fn a_batch_continues_after_the_job_it_is_given() {
        let mut host = host();
        host.snapshot
            .per_job
            .executions
            .insert(NEWER.into(), finished(NEWER, 20));
        let released = [JOB, NEWER].map(String::from).into();
        assert_eq!(host.forgettable_executions(None, 1, &released), [JOB]);
        assert_eq!(
            host.forgettable_executions(Some(JOB), 1, &released),
            [NEWER]
        );
    }
}
