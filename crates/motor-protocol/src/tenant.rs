//! Host-to-tenant control frames. These are not client credentials: the guest
//! accepts them only on its host-CID-only vsock listeners.
use crate::Uuid;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

/// Raw read-only credential drive: magic, a fresh per-start 128-bit nonce,
/// little-endian u32 JSON length, then a `RemoteCacheRequest`. Block-alignment
/// padding follows the JSON. The helper passes the same nonce as 32 hex digits
/// under `REMOTE_CACHE_NONCE_CMDLINE_KEY` on the trusted kernel command line.
pub const REMOTE_CACHE_DRIVE_MAGIC: &[u8] = b"MOTORCACHE\0\x01";
pub const REMOTE_CACHE_DRIVE_NONCE_BYTES: usize = 16;
pub const REMOTE_CACHE_NONCE_CMDLINE_KEY: &str = "motor.cache_nonce";
pub const REMOTE_CACHE_DRIVE_MAX_BYTES: usize = 3 * 65536 + 1024;

/// Cache credentials on a job VM's boot drive, never a job frame. Deliberately not
/// Debug: these strings contain credentials. Decode errors must be discarded.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteCacheRequest {
    pub op: String,
    pub config: Zeroizing<String>,
    pub read_key: Zeroizing<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_key: Option<Zeroizing<String>>,
}

/// Owns a parsed administrative frame until its string allocations can be
/// erased. It has no Debug implementation because malformed fields may also
/// contain credentials. Borrow it for decoding rather than cloning its Value.
pub struct SecretJson(serde_json::Value);

impl SecretJson {
    pub fn new(value: serde_json::Value) -> Self {
        Self(value)
    }
    pub fn value(&self) -> &serde_json::Value {
        &self.0
    }
    pub fn value_mut(&mut self) -> &mut serde_json::Value {
        &mut self.0
    }
}

impl Drop for SecretJson {
    fn drop(&mut self) {
        erase_json(&mut self.0);
    }
}

fn erase_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => text.zeroize(),
        serde_json::Value::Array(values) => values.iter_mut().for_each(erase_json),
        serde_json::Value::Object(values) => {
            for (mut key, mut value) in std::mem::take(values) {
                key.zeroize();
                erase_json(&mut value);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod secret_json_tests {
    use super::*;

    #[test]
    fn administrative_frames_erase_nested_strings_and_malformed_field_names() {
        let mut value =
            serde_json::json!({"READ-SECRET":["WRITE-SECRET", {"nested":"another-secret"}]});
        erase_json(&mut value);
        assert_eq!(value, serde_json::json!({}));
        let mut value = serde_json::json!(["READ-SECRET", ["WRITE-SECRET"]]);
        erase_json(&mut value);
        assert_eq!(value, serde_json::json!(["", [""]]));
    }

    #[test]
    fn provisioning_requests_keep_each_file_in_a_zeroizing_buffer() {
        let request: RemoteCacheRequest = serde_json::from_value(serde_json::json!({
            "op":"set_remote_cache","config":"{}","read_key":"READ-SECRET","write_key":"WRITE-SECRET"
        })).unwrap();
        fn zeroizing(_: &Zeroizing<String>) {}
        zeroizing(&request.config);
        zeroizing(&request.read_key);
        zeroizing(request.write_key.as_ref().unwrap());
        assert!(request.valid());
    }
}

impl RemoteCacheRequest {
    /// Inspect types before copying: a serde type error can allocate an error
    /// string quoting the credential it rejected.
    pub fn parse(value: &serde_json::Value) -> Option<Self> {
        let object = value.as_object()?;
        if value["op"] != "set_remote_cache"
            || object
                .keys()
                .any(|key| !matches!(key.as_str(), "op" | "config" | "read_key" | "write_key"))
        {
            return None;
        }
        let config = value["config"].as_str()?;
        let read_key = value["read_key"].as_str()?;
        let write_key = match object.get("write_key") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(value.as_str()?),
        };
        if [Some(config), Some(read_key), write_key]
            .into_iter()
            .flatten()
            .any(|file| file.is_empty() || file.len() > 64 * 1024)
        {
            return None;
        }
        Some(Self {
            op: "set_remote_cache".into(),
            config: config.to_owned().into(),
            read_key: read_key.to_owned().into(),
            write_key: write_key.map(|key| key.to_owned().into()),
        })
    }

    pub fn valid(&self) -> bool {
        self.op == "set_remote_cache"
            && [&self.config, &self.read_key]
                .into_iter()
                .chain(self.write_key.iter())
                .all(|file| !file.is_empty() && file.len() <= 64 * 1024)
    }
}

/// Upper bound on runner startup, including cleanup of old state on the disk.
/// The agent checks process liveness throughout the wait and reports progress.
pub const TENANT_RUNNER_READINESS_WAIT: Duration = Duration::from_secs(15 * 60);

/// Room for the rest of a fresh attach around the readiness wait: setting the
/// clock and network, mounting and laying out the tenant disk, binding tool
/// directories, the reflink probe, and writing the reply.
pub const TENANT_ATTACH_SETUP_MARGIN: Duration = Duration::from_secs(30);

/// How long the host waits for the guest's reply to a fresh attach. It must
/// outlast the guest's own readiness wait, so that a runner that never becomes
/// ready is reported by the guest's error instead of a host read timeout.
pub const TENANT_ATTACH_READ_DEADLINE: Duration = Duration::from_secs(
    TENANT_RUNNER_READINESS_WAIT.as_secs() + TENANT_ATTACH_SETUP_MARGIN.as_secs(),
);

/// Extra attach time for disk recovery, separate from runner startup.
pub const TENANT_RECOVERY_ALLOWANCE: Duration = Duration::from_secs(600);
/// Leave time to terminate a timed-out check and return its failure to the host.
pub const TENANT_RECOVERY_REPLY_MARGIN: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LeasePurpose {
    Run,
    Attach,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifiedLease {
    pub jti: Uuid,
    pub purpose: LeasePurpose,
    pub sub: String,
    pub vcpus: u32,
    /// Host-verified job cap; absence retains the runner's per-vCPU rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_mib: Option<u64>,
    /// Extra memory in MiB above `mem_mib` for the job's systemd unit; never
    /// changes the stated memory reservation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_burst_mib: Option<u64>,
    /// Broker affinity key for a kept VM disk, not a local disk identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_key_hash: Option<String>,
    /// Opt in to durable mirror-ref reports on the tenant event channel.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mirror_reports: bool,
    /// Immutable host permission ceiling from first claim, not a promise of writes.
    /// The runner additionally requires its account's active write key and a cleared
    /// emergency cache-write block.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_write: bool,
    pub platform: String,
    pub net: bool,
    pub max_s: u64,
    pub exp: u64,
}

#[cfg(test)]
mod verified_lease_tests {
    use super::*;

    #[test]
    fn workspace_key_hash_is_additive_and_omitted_at_default() {
        let legacy = serde_json::json!({
            "jti":"019e4567-89ab-7cde-8012-3456789abcde", "purpose":"run",
            "sub":"acct:test", "vcpus":4, "platform":"macos-arm64",
            "net":false, "max_s":60, "exp":1234
        });
        let mut lease: VerifiedLease = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(lease.workspace_key_hash, None);
        assert_eq!(serde_json::to_value(&lease).unwrap(), legacy);

        lease.workspace_key_hash = Some("broker-affinity-key".into());
        let mut expected = legacy;
        expected["workspace_key_hash"] = "broker-affinity-key".into();
        assert_eq!(serde_json::to_value(&lease).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<VerifiedLease>(expected).unwrap(),
            lease
        );
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TenantEventKind {
    Admitted,
    Refused,
    Started,
    Terminal,
    Idle,
    SetupPhase,
    MirrorRefs,
}

/// A ref holding a verified imported commit, or a ref the guest removed.
/// Exactly one of `repository` and `dependency` identifies a known mirror;
/// both are absent when its local identity metadata is missing or invalid.
/// A removed unreadable ref has an empty `commit` because its target is unknown.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MirrorRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependency: Option<String>,
    pub reference: String,
    pub commit: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MirrorRefReport {
    pub imported: bool,
    pub refs: Vec<MirrorRef>,
    /// Oldest reports discarded when the bounded retained guest queue filled.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped_reports: u64,
}
fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RefusedCause {
    Mismatch,
    Rejected,
    Disconnect,
    Expired,
}

/// Job-private compiler cache counts. Untrusted measurement only, never billing
/// or admission input and never forwarded to the broker.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteCacheTotals {
    pub hits: u64,
    pub misses: u64,
    pub errors: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub puts_accepted: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub puts_duplicate: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub puts_failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub puts_refused: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub put_bytes_accepted: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TenantEvent {
    pub event_seq: u64,
    pub event: TenantEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jti: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<RefusedCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<TenantSetupPhase>,
    /// Final job-unit peak from the trusted launcher summary, rounded up to MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_peak_mib: Option<u64>,
    /// Guest-sampled peak of anonymous, shared and kernel memory, rounded up to
    /// MiB. Untrusted display-only telemetry, never used for admission, placement
    /// or billing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_working_peak_mib: Option<u64>,
    /// Final integral above the lease's stated `mem_mib`, in MiB-milliseconds.
    /// Absence means not measured or no burst; null means measured but not
    /// attributable to this job.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "nullable_u64"
    )]
    pub mem_over_mib_ms: Option<Option<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_cache_totals: Option<RemoteCacheTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_refs: Option<MirrorRefReport>,
}

/// Best-effort cumulative guest telemetry, not an admission or placement input.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemorySample {
    pub jti: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_working_peak_mib: Option<u64>,
    /// Cumulative working-set integral above the lease's stated `mem_mib`, in
    /// MiB-milliseconds. Absence means not measured or no burst; null means
    /// measured but not attributable to this job, including interrupted sampling.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "nullable_u64"
    )]
    pub mem_over_mib_ms: Option<Option<u64>>,
}

fn nullable_u64<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<u64>>, D::Error> {
    Option::<u64>::deserialize(deserializer).map(Some)
}

/// Trusted operation names only; never command arguments, paths or peer text.
/// The last report of a job's start lists all of its steps in `phase`, as
/// `steps in ms: <name>=<time>, ...`, so that a host logs them in one line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TenantSetupPhase {
    pub phase: String,
    pub finished: bool,
    pub elapsed_ms: u64,
    /// Set to true while a preparation that was told to stop is still running.
    /// The runner then accepts no job and may keep writing to the checkout, so
    /// the host must not offer it. False says that the preparation returned.
    /// Absent on reports about single operations, which say nothing about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overdue: Option<bool>,
}

/// The event sequence allocated before a lifecycle connection began. Events at
/// or below this watermark are replay, even if they arrive much later.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TenantReplayBoundary {
    pub through_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TenantAgentRequest {
    RecoverWorkspace {
        budget_ms: u64,
    },
    AttachTenant {
        generation: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        recovery_required: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        forked: bool,
        /// Names the current boot of the server. What a guest flushes to its
        /// disk survives the guest but not a crash of the server, so the guest
        /// trusts what an earlier one left only within the same boot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_boot_id: Option<String>,
        unix_ms: u64,
        seed: String,
        address: String,
        gateway: String,
        resolvers: Vec<String>,
        hostname: String,
        machine_id: String,
    },
    Cancel {
        job_id: Uuid,
    },
    Drain {
        deadline_s: u64,
        exit_after: bool,
    },
    Resume,
    SetRemoteCacheWriteBlock {
        blocked: bool,
    },
    Status,
    Diagnostics {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        https: bool,
        /// Return the runner's journal from this Unix time on, rather than its
        /// last 64 entries. Older runners ignore this and the fields below.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since_unix_s: Option<u64>,
        /// End of the journal window, in Unix seconds; only with `since_unix_s`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until_unix_s: Option<u64>,
        /// Keep only journal entries that name this job.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        jti: Option<Uuid>,
    },
}

#[cfg(test)]
mod attach_tenant_tests {
    use super::*;

    #[test]
    fn forked_and_the_server_boot_are_additive_and_omitted_at_their_defaults() {
        let legacy = serde_json::json!({
            "op": "attach_tenant", "generation": 1, "unix_ms": 2,
            "seed": "seed", "address": "10.200.1.2/30", "gateway": "10.200.1.1",
            "resolvers": ["1.1.1.1"], "hostname": "host", "machine_id": "id"
        });
        let mut request: TenantAgentRequest = serde_json::from_value(legacy.clone()).unwrap();
        assert!(matches!(
            request,
            TenantAgentRequest::AttachTenant { forked: false, .. }
        ));
        assert_eq!(serde_json::to_value(&request).unwrap(), legacy);
        let TenantAgentRequest::AttachTenant { forked, .. } = &mut request else {
            unreachable!()
        };
        *forked = true;
        let mut expected = legacy.clone();
        expected["forked"] = true.into();
        assert_eq!(serde_json::to_value(&request).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<TenantAgentRequest>(expected).unwrap(),
            request
        );
        let mut booted = legacy.clone();
        booted["host_boot_id"] = "boot".into();
        let request: TenantAgentRequest = serde_json::from_value(booted.clone()).unwrap();
        assert!(matches!(
            &request,
            TenantAgentRequest::AttachTenant { host_boot_id: Some(id), .. } if id == "boot"
        ));
        assert_eq!(serde_json::to_value(request).unwrap(), booted);
        let mut explicit_false = legacy.clone();
        explicit_false["forked"] = false.into();
        let request: TenantAgentRequest = serde_json::from_value(explicit_false).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), legacy);
    }
}
