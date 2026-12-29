use serde::{Deserialize, Serialize};

pub const ISSUER: &str = "https://runners.cortexkit.io";
pub const JWKS_URL: &str = "https://runners.cortexkit.io/.well-known/jwks.json";
pub const WORKER_AUDIENCE: &str = "cortexkit-runners";
pub const CLOCK_SKEW_S: u64 = 60;
pub const MAX_TOKEN_LIFETIME_S: u64 = 300;
pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
pub(crate) const MAX_LEASE_WAIT_S: u8 = 80;

pub fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub fn valid_job_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            14 => b == b'7',
            19 => b"89ab".contains(&b),
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

/// The runner's per-job kill cap, not an admission RAM reservation.
pub fn memory_max_mib(vcpus: u32) -> u64 {
    (u64::from(vcpus) * 3584).max(16384)
}

/// The runners contract's per-job memory figure, in MiB, for `vcpus`: 3.5 GiB
/// per vCPU, at least 4 GiB and at most 16 GiB. The broker counts it against a
/// first-party host's free memory when it places a job, and the job token
/// states it.
pub fn job_memory_mib(vcpus: u32) -> u64 {
    (u64::from(vcpus) * 3584).clamp(4096, 16384)
}

/// The first-party broker default before applying the host's memory ceiling:
/// 1.5 GiB per vCPU rounded up to whole GiB, at least 4 GiB but no more than
/// 2 GiB per vCPU.
pub fn first_party_default_mem_mib(vcpus: u32) -> u64 {
    let vcpus = u64::from(vcpus);
    ((1536 * vcpus).div_ceil(1024) * 1024)
        .max(4096)
        .min(2048 * vcpus)
}

/// The smallest memory a first-party token may state for `vcpus` without a
/// retained formula. The broker clamps its default to the placed host's
/// per-job memory ceiling. Verifiers may not know that ceiling, so the floor
/// stops at 16 GiB, the smallest ceiling the broker sets for a first-party host.
pub fn first_party_mem_floor_mib(vcpus: u32) -> u64 {
    first_party_default_mem_mib(vcpus).min(16384)
}

/// Whether a first-party token carries whole-GiB memory at the floor, or
/// either retained broker formula. Hosts additionally bound stated memory by
/// the placed tenant's RAM minus its configured reserve.
pub fn first_party_mem_mib_accepted(vcpus: u32, mem_mib: u64) -> bool {
    mem_mib == job_memory_mib(vcpus)
        || mem_mib == memory_max_mib(vcpus)
        || (mem_mib.is_multiple_of(1024) && mem_mib >= first_party_mem_floor_mib(vcpus))
}

/// The smallest memory per leased vCPU a Boat token may state. Below 1 GiB per
/// vCPU the token is malformed or names a sandbox in which builds would be
/// killed for memory.
pub const BOAT_MIN_MEM_MIB_PER_VCPU: u64 = 1024;

/// The `mem_mib` values a Boat job token may state for `vcpus`. CLOUD's
/// contract makes a Boat token's `mem_mib` the chosen sandbox size's measured
/// usable memory (13312 or 13444 MiB for the 8-vCPU large size, 14336 MiB in
/// the recorded test size), not [`memory_max_mib`]. That memory may be below
/// the formula, so it is accepted from the per-vCPU floor up to the formula.
/// The requester and the in-sandbox endpoint must apply this same range: a
/// token one side accepts and the other refuses wastes a paid Boat booking.
pub fn boat_memory_range(vcpus: u32) -> std::ops::RangeInclusive<u64> {
    u64::from(vcpus).saturating_mul(BOAT_MIN_MEM_MIB_PER_VCPU)..=memory_max_mib(vcpus)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequesterJwk {
    pub kty: String,
    pub crv: String,
    pub x: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    pub host: String,
    #[serde(deserialize_with = "required_nullable")]
    pub vm: Option<String>,
}

impl Placement {
    /// Saved placements keep the host name but not the connection details.
    /// On overflow machines the client, not the server, reports the job's
    /// outcome to the broker. The prefix identifies those jobs after a restart.
    /// This classifies a placement; it does not validate a lease.
    pub fn overflow_machine(&self) -> Option<&str> {
        self.host.strip_prefix("boat:")
    }

    pub fn is_overflow(&self) -> bool {
        self.overflow_machine().is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    Run,
    Attach,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Confirmation {
    pub jkt: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claims {
    pub iss: String,
    pub aud: String,
    pub sub: String,
    pub jti: String,
    pub iat: u64,
    pub exp: u64,
    pub vcpus: u32,
    pub mem_mib: u64,
    pub platform: String,
    pub net: bool,
    pub placement: Placement,
    pub max_s: u64,
    pub cnf: Confirmation,
    pub purpose: Purpose,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_workspace_hash"
    )]
    pub workspace_key_hash: Option<String>,
    /// Only an explicit true authorizes job cache writes on registered hosts.
    /// Preserve false separately from absence so signed claim bytes round-trip.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_boolean"
    )]
    pub cache_write: Option<bool>,
    /// Extra memory (whole MiB) above `mem_mib` on registered hosts, when
    /// enabled by the broker. See [`Self::mem_burst_mib_accepted`] for the
    /// bounds. Always the last payload key.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_memory"
    )]
    pub mem_burst_mib: Option<u64>,
}

impl Claims {
    pub fn cache_write_accepted(&self) -> bool {
        self.cache_write.is_none() || !self.aud.starts_with("boat:")
    }

    /// A burst is never allowed on Boat. Registered hosts accept the original
    /// `min(floor(mem_mib / 2), 8192)`, or, below 2 GiB per vCPU, a burst that
    /// keeps the total at or below `2048 * vcpus + min(1024 * vcpus, 8192)`.
    pub fn mem_burst_mib_accepted(&self) -> bool {
        self.mem_burst_mib.is_none_or(|burst| {
            let vcpus = u64::from(self.vcpus);
            let old_default = 2048 * vcpus;
            let old_limit = old_default + (1024 * vcpus).min(8192);
            !self.aud.starts_with("boat:")
                && (burst == (self.mem_mib / 2).min(8192)
                    || (self.mem_mib < old_default && burst <= old_limit - self.mem_mib))
        })
    }
}

/// `mem_mib` plus the accepted burst, if present. An invalid burst or an
/// unrepresentable sum has no valid limit and must not be used to run a job.
pub fn memory_limit_mib(claims: &Claims) -> Option<u64> {
    if !claims.mem_burst_mib_accepted() {
        return None;
    }
    claims
        .mem_mib
        .checked_add(claims.mem_burst_mib.unwrap_or(0))
}

// Boat sandbox job tokens omit the hash; registered hosts require it during verification.
// An explicit null is not a hash on either path.
fn present_workspace_hash<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeasePlacement {
    Boat,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseRequest {
    pub job_id: String,
    pub vcpus: u32,
    pub platform: String,
    pub net: bool,
    /// Opaque base64url HMAC-SHA256 from the caller's per-machine salt.
    pub workspace_key_hash: String,
    /// Opaque base64url HMAC-SHA256 from the caller's per-machine salt.
    pub repo_hash: String,
    #[serde(deserialize_with = "required_nullable")]
    pub placement_hint: Option<Placement>,
    /// A host the broker must not place this lease on, even when
    /// `placement_hint` names it: null, or a host id in the common name
    /// grammar. Required on the wire, and covered by the lease hash, so every
    /// re-request of a job must repeat the value it was first sent with.
    #[serde(deserialize_with = "required_nullable")]
    pub avoid_host: Option<String>,
    pub timeout_s: u64,
    /// False restricts placement to registered hosts; true lets the broker
    /// spill the lease to Boat. The broker refuses a lease body without it
    /// (400 `bad_request`), so every newly built request must set it. It stays
    /// optional in this type so lease requests that ck-motor stored before it
    /// always sent the member still deserialize; re-sent unchanged, the broker
    /// refuses them.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_boolean"
    )]
    pub allow_spill: Option<bool>,
    pub requester_jwk: RequesterJwk,
    /// Original whole-GiB statement; the broker applies the per-vCPU floor.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_memory"
    )]
    pub mem_mib: Option<u64>,
    /// Operator-selected Boat placement; absent ordinary leases keep their bytes.
    #[serde(default, deserialize_with = "optional_placement")]
    pub placement: Option<LeasePlacement>,
    /// Tenant-scoped waiter identity shared by successive bookings of one job.
    #[serde(default, deserialize_with = "optional_queue_key")]
    pub queue_key: Option<String>,
    /// Which client asks. Absent from requests of clients that don't say it.
    #[serde(default, deserialize_with = "optional_client")]
    pub client: Option<ClientInfo>,
    /// How long the broker may hold this attempt, not part of the lease identity.
    #[serde(default, deserialize_with = "optional_wait_s")]
    pub wait_s: Option<u8>,
}

/// Which client sends a request, and what it can do that the first version of these
/// requests didn't ask for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClientInfo {
    version: String,
    can: Vec<String>,
}

impl ClientInfo {
    /// `None` if the broker would refuse it: the version has 1 to 64 printable ASCII
    /// characters, and there are at most 32 distinct words of 1 to 48 lower-case letters,
    /// digits or underscores.
    pub fn new(version: String, can: Vec<String>) -> Option<Self> {
        let word = |word: &String| {
            (1..=48).contains(&word.len())
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        };
        let valid = (1..=64).contains(&version.len())
            && version.bytes().all(|b| (b' '..=b'~').contains(&b))
            && can.len() <= 32
            && can
                .iter()
                .enumerate()
                .all(|(i, capability)| word(capability) && !can[..i].contains(capability));
        valid.then_some(Self { version, can })
    }
    pub fn version(&self) -> &str {
        &self.version
    }
    pub fn can(&self) -> &[String] {
        &self.can
    }
}

impl<'de> Deserialize<'de> for ClientInfo {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Members {
            version: String,
            can: Vec<String>,
        }
        let members = Members::deserialize(deserializer)?;
        Self::new(members.version, members.can)
            .ok_or_else(|| serde::de::Error::custom("invalid client"))
    }
}

/// Present means a client, never `null`.
fn optional_client<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ClientInfo>, D::Error> {
    ClientInfo::deserialize(deserializer).map(Some)
}

fn optional_wait_s<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u8>, D::Error> {
    let wait_s = u8::deserialize(deserializer)?;
    if wait_s > MAX_LEASE_WAIT_S {
        return Err(serde::de::Error::custom("wait_s must be at most 80"));
    }
    Ok(Some(wait_s))
}

impl Serialize for LeaseRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        if self.wait_s.is_some_and(|wait_s| wait_s > MAX_LEASE_WAIT_S) {
            return Err(serde::ser::Error::custom("wait_s must be at most 80"));
        }
        let mut body = serializer.serialize_struct(
            "LeaseRequest",
            10 + usize::from(self.allow_spill.is_some())
                + usize::from(self.mem_mib.is_some())
                + usize::from(self.placement.is_some())
                + usize::from(self.queue_key.is_some())
                + usize::from(self.client.is_some())
                + usize::from(self.wait_s.is_some()),
        )?;
        body.serialize_field("job_id", &self.job_id)?;
        body.serialize_field("vcpus", &self.vcpus)?;
        body.serialize_field("platform", &self.platform)?;
        body.serialize_field("net", &self.net)?;
        body.serialize_field("workspace_key_hash", &self.workspace_key_hash)?;
        body.serialize_field("repo_hash", &self.repo_hash)?;
        body.serialize_field("placement_hint", &self.placement_hint)?;
        body.serialize_field("avoid_host", &self.avoid_host)?;
        body.serialize_field("timeout_s", &self.timeout_s)?;
        // Preserve the bytes of old stored requests. Requests with a client
        // name or wait setting use the broker's canonical order.
        let legacy_order = self.mem_mib.is_none()
            && self.queue_key.is_none()
            && self.client.is_none()
            && self.wait_s.is_none();
        if !legacy_order {
            body.serialize_field("requester_jwk", &self.requester_jwk)?;
        }
        if let Some(allow_spill) = self.allow_spill {
            body.serialize_field("allow_spill", &allow_spill)?;
        }
        if legacy_order {
            body.serialize_field("requester_jwk", &self.requester_jwk)?;
        }
        if let Some(mem_mib) = self.mem_mib {
            body.serialize_field("mem_mib", &mem_mib)?;
        }
        if let Some(placement) = self.placement {
            body.serialize_field("placement", &placement)?;
        }
        if let Some(queue_key) = &self.queue_key {
            body.serialize_field("queue_key", queue_key)?;
        }
        if let Some(client) = &self.client {
            body.serialize_field("client", client)?;
        }
        if let Some(wait_s) = self.wait_s {
            body.serialize_field("wait_s", &wait_s)?;
        }
        body.end()
    }
}

fn optional_queue_key<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

fn optional_placement<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<LeasePlacement>, D::Error> {
    LeasePlacement::deserialize(deserializer).map(Some)
}

fn optional_boolean<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<bool>, D::Error> {
    bool::deserialize(deserializer).map(Some)
}

fn optional_memory<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    u64::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReattachRequest {
    pub requester_jwk: RequesterJwk,
    /// Which client asks. Absent from requests of clients that don't say it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_client"
    )]
    pub client: Option<ClientInfo>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ReleaseRequest {}

impl<'de> Deserialize<'de> for ReleaseRequest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let body = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        if !body.is_empty() {
            return Err(serde::de::Error::custom(
                "release body must be an empty object",
            ));
        }
        Ok(Self {})
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseReply {
    pub job_id: String,
    pub release_at_ms: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseResponse {
    pub lease_id: String,
    pub job_id: String,
    pub placement: Placement,
    pub endpoint: String,
    pub endpoint_spki_sha256: String,
    pub job_token: String,
    pub token_expires_at_ms: u64,
    pub max_s: u64,
    pub reserved_vcpu_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Challenge {
    pub nonce: String,
    pub host_id: String,
    pub ts: u64,
}

/// Prelude versions are closed even though additional object fields are ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Version1;

impl TryFrom<u8> for Version1 {
    type Error = &'static str;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unsupported lease prelude version")
        }
    }
}
impl From<Version1> for u8 {
    fn from(_: Version1) -> Self {
        1
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Prelude {
    LeaseHello {
        v: Version1,
        token: String,
        requester_jwk: RequesterJwk,
    },
    Challenge(Challenge),
    ChallengeResponse {
        sig: String,
    },
    LeaseOk {},
    LeaseRefused {
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Reserved,
    Admitted,
    Started,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunningJob {
    pub job_id: String,
    pub state: JobState,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WarmVm {
    pub tenant: String,
    pub workspace_key_hash: String,
    pub vm: String,
    /// True while a lease on this workspace is Admitted or Started on the host,
    /// so the broker places the workspace's next job on another host when one
    /// fits. Absent means false; hosts send it only when true, which keeps an
    /// idle entry's bytes as they were before the field existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub busy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Heartbeat {
    pub free_vcpus: u64,
    pub free_mem_mib: u64,
    pub queued: u64,
    pub warm: Vec<WarmVm>,
    pub running: Vec<RunningJob>,
    pub healthy: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draining: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revoked_ack: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tenant_disk: Vec<TenantDisk>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed_gone: Vec<String>,
    /// Granted whole-machine reservation on a macOS host. Omitted otherwise.
    #[serde(
        default,
        skip_serializing_if = "std::ops::Not::not",
        deserialize_with = "deserialize_reservation_active"
    )]
    pub reservation_active: bool,
    /// The latest end named so far for that whole reservation, in Unix
    /// milliseconds; its holder can still extend it. The broker refuses the
    /// heartbeat when this comes without `reservation_active`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation_until_ms: Option<u64>,
}

fn deserialize_reservation_active<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    if bool::deserialize(deserializer)? {
        Ok(true)
    } else {
        Err(serde::de::Error::custom(
            "reservation_active must be true or omitted",
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantDisk {
    pub tenant: String,
    pub disk_free_gib: u64,
    pub disk_total_gib: u64,
}

pub const REVOKED_LIMIT: usize = 256;
pub const CLOSED_GONE_LIMIT: usize = 1024;

pub fn valid_erasure_subject(subject: &str) -> bool {
    let Some(id) = subject
        .strip_prefix("acct:")
        .or_else(|| subject.strip_prefix("org:"))
    else {
        return false;
    };
    id.len() == 26
        && matches!(id.as_bytes()[0], b'0'..=b'7')
        && id
            .bytes()
            .all(|c| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&c))
}

pub fn valid_closed_gone(subjects: &[String]) -> bool {
    subjects.len() <= CLOSED_GONE_LIMIT
        && subjects.windows(2).all(|pair| pair[0] < pair[1])
        && subjects
            .iter()
            .all(|subject| valid_erasure_subject(subject))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revocation {
    pub job_id: String,
    #[serde(with = "epoch_millis")]
    pub until_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedDeadline {
    pub job_id: String,
    #[serde(with = "epoch_millis")]
    pub until_ms: u64,
}

mod epoch_millis {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let value = String::deserialize(deserializer)?;
        let number = value.parse::<u64>().map_err(serde::de::Error::custom)?;
        if number.to_string() != value || number > super::MAX_SAFE_INTEGER {
            return Err(serde::de::Error::custom("noncanonical epoch milliseconds"));
        }
        Ok(number)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatReply {
    pub ignored: Vec<String>,
    pub closed_subjects: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_bool"
    )]
    pub draining: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deadlines"
    )]
    pub deadlines: Option<Vec<ConfirmedDeadline>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "revocations"
    )]
    pub revoked: Option<Vec<Revocation>>,
}

fn deadlines<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<ConfirmedDeadline>>, D::Error> {
    let rows = Vec::<ConfirmedDeadline>::deserialize(deserializer)?;
    let mut ids = std::collections::BTreeSet::new();
    if rows.is_empty()
        || rows.len() > 64
        || rows
            .iter()
            .any(|row| !crate::valid_job_id(&row.job_id) || !ids.insert(&row.job_id))
    {
        return Err(serde::de::Error::custom("invalid deadline list"));
    }
    Ok(Some(rows))
}

/// Reads the fence independently of legacy heartbeat reply fields. A malformed
/// list must be discarded in full, without discarding an accepted heartbeat.
pub fn heartbeat_revocations(bytes: &[u8]) -> Result<Option<Vec<Revocation>>, serde_json::Error> {
    #[derive(Deserialize)]
    struct Fence {
        #[serde(default, deserialize_with = "revocations")]
        revoked: Option<Vec<Revocation>>,
    }
    serde_json::from_slice::<Fence>(bytes).map(|reply| reply.revoked)
}

fn present_bool<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<bool>, D::Error> {
    bool::deserialize(deserializer).map(Some)
}

fn revocations<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<Revocation>>, D::Error> {
    let entries = Vec::<Revocation>::deserialize(deserializer)?;
    let mut jobs = std::collections::BTreeSet::new();
    if entries.len() > REVOKED_LIMIT
        || entries
            .iter()
            .any(|entry| !crate::valid_job_id(&entry.job_id) || !jobs.insert(&entry.job_id))
        || entries
            .windows(2)
            .any(|pair| (pair[0].until_ms, &pair[0].job_id) > (pair[1].until_ms, &pair[1].job_id))
    {
        return Err(serde::de::Error::custom("invalid revocation list"));
    }
    Ok(Some(entries))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageOutcome {
    Exit,
    Signal,
    Timeout,
    Cancelled,
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OomKill {
    JobLimit,
    HostPressure,
    HostOom,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    pub job_id: String,
    pub vcpus: u32,
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    #[serde(deserialize_with = "required_nullable")]
    pub mem_peak_mib: Option<u64>,
    #[serde(deserialize_with = "required_nullable")]
    pub egress_bytes: Option<u64>,
    pub outcome: UsageOutcome,
    /// Optional telemetry: preserve absent legacy reports and explicit null
    /// peaks separately so canonical usage bytes and signatures round-trip.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nullable"
    )]
    pub mem_working_peak_mib: Option<Option<u64>>,
    /// Working-set integral above stated `mem_mib`, excluding file cache, in
    /// MiB·ms. Send only when the token carried `mem_burst_mib` and measured;
    /// absence is not a zero measurement.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nullable"
    )]
    pub mem_over_mib_ms: Option<Option<u64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_oom_kill"
    )]
    pub oom_kill: Option<OomKill>,
}

fn present_oom_kill<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<OomKill>, D::Error> {
    OomKill::deserialize(deserializer).map(Some)
}

fn present_nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

fn required_nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageReply {
    pub job_id: String,
    pub settled_vcpu_ms: u64,
    pub released_vcpu_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stored_placement_identifies_overflow_by_host_not_vm() {
        for (host, vm, machine) in [
            ("build-1", Some("boat:vm"), None),
            ("boat-1", None, None),
            ("boat:vm", Some("vm"), Some("vm")),
            ("boat:vm", None, Some("vm")),
        ] {
            let saved = json!({"host": host, "vm": vm});
            let placement: Placement = serde_json::from_value(saved.clone()).unwrap();
            assert_eq!(placement.overflow_machine(), machine);
            assert_eq!(placement.is_overflow(), machine.is_some());
            assert_eq!(serde_json::to_value(placement).unwrap(), saved);
        }
    }

    #[test]
    fn warm_busy_is_optional_and_sent_only_when_true() {
        let legacy = json!({
            "tenant": "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "workspace_key_hash": "A".repeat(43),
            "vm": "vm",
        });
        let mut warm: WarmVm = serde_json::from_value(legacy.clone()).unwrap();
        assert!(!warm.busy);
        assert_eq!(serde_json::to_value(&warm).unwrap(), legacy);
        warm.busy = true;
        let mut with_busy = legacy.clone();
        with_busy["busy"] = json!(true);
        assert_eq!(serde_json::to_value(&warm).unwrap(), with_busy);
        assert!(serde_json::from_value::<WarmVm>(with_busy).unwrap().busy);
        let mut explicit_false = legacy;
        explicit_false["busy"] = json!(false);
        assert!(
            !serde_json::from_value::<WarmVm>(explicit_false)
                .unwrap()
                .busy
        );
    }
}
