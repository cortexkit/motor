use super::{Admission, Config, Inner, Job, RefusalReason, Run, Runner};
use motor_protocol::VerifiedLease;
use std::io;

/// The vCPUs a VM job books: status, leases, slots and billing all use this.
/// It is not the VM's processor count. A Hyper-V machine may give its job VM
/// more processors (`vm_processors` in `vm.toml`) out of its own idle capacity;
/// the job still books and pays for 4, so keep the two apart.
pub(super) const VM_VCPUS: u32 = 4;
const MACOS_VM_MEMORY_MIB: u64 = 6144;

impl Config {
    pub(super) fn vm_memory_mib(&self) -> Option<u64> {
        if self.macos_instance() {
            Some(MACOS_VM_MEMORY_MIB)
        } else {
            #[cfg(any(windows, test))]
            if self.windows_instance() {
                return self.windows.as_ref().map(|vm| vm.memory_mib);
            }
            None
        }
    }

    /// Read the admission record at the cache commit point, rather than
    /// carrying a host-only routing hint through the VM launch protocol.
    pub(crate) fn job_workspace_key(&self, id: motor_protocol::Uuid) -> Option<String> {
        self.vm_tenant_channels.as_ref()?;
        #[derive(serde::Deserialize)]
        struct AdmissionKey {
            workspace_key_hash: Option<String>,
        }
        let path = self
            .state_dir()
            .join("jobs")
            .join(id.to_string())
            .join("record.json");
        match crate::storage::read_json::<AdmissionKey>(&path) {
            Ok(record) => record.workspace_key_hash,
            Err(error) => {
                tracing::warn!(job_id = %id, %error, "cannot read kept disk's workspace affinity key");
                None
            }
        }
    }
}

impl Runner {
    pub(crate) fn accept_tenant(
        &self,
        request: Run,
        lease: &VerifiedLease,
    ) -> io::Result<Admission> {
        self.accept_from(request, false, Some(lease), |job| {
            self.apply_tenant_lease(job, lease)
        })
    }

    fn apply_tenant_lease(&self, job: &mut Job, lease: &VerifiedLease) {
        let config = self.config();
        if config.vm_instance() {
            job.workspace_key_hash.clone_from(&lease.workspace_key_hash);
            return;
        }
        // One Boat image serves every account, so only the lease can name the
        // one in this job's fixed checkout path.
        job.fixed_path_account = Some(&lease.sub)
            .filter(|subject| {
                config.boat_profile && crate::caller_path::fixed_options::valid_account(subject)
            })
            .cloned();
        job.memory_stated_mib = lease
            .mem_mib
            .filter(|&memory| memory > 0 && config.tenant_vm && !config.boat_profile);
        job.memory_burst_mib = lease
            .mem_burst_mib
            .filter(|_| job.memory_stated_mib.is_some());
        job.mem_over_mib_ms = job.memory_burst_mib.map(|_| Default::default());
        job.cache_write_account =
            config.tenant_cache_grant(job.id, lease.cache_write.then_some(lease.sub.as_str()));
        job.cache_write = job.cache_write_account.is_some();
    }

    pub(super) fn vm_tenant_refusal(
        &self,
        inner: &Inner,
        lease: Option<&VerifiedLease>,
        record: bool,
    ) -> Option<(RefusalReason, String)> {
        let lease = lease.filter(|_| self.config().vm_instance())?;
        let rejected = |detail| Some((RefusalReason::RequestRejected, detail));
        let Some(memory) = self.config().vm_memory_mib() else {
            return rejected("VM memory is not configured".into());
        };
        if lease.mem_mib.is_some_and(|requested| requested > memory) {
            return rejected(format!("lease mem_mib exceeds the VM's {memory} MiB"));
        }
        if lease.vcpus != VM_VCPUS {
            return rejected(format!("lease vcpus must equal {VM_VCPUS}"));
        }
        if !self.admission_closed(inner) && self.granted_hold_refuses(record) {
            return Some((
                RefusalReason::RunnerFull,
                "capacity: runner has granted an exclusive hold".into(),
            ));
        }
        None
    }
}
