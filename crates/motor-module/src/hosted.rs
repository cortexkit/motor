//! Broker credentials and saved routes are independent of the build-server SSH
//! connector. Hosted jobs keep their route even after hosted routing is disabled.
pub(crate) mod account;
pub(crate) mod check;
mod client_info;
pub(crate) mod fence_probe;
mod finish;
pub(crate) mod first;
mod lease_wait;
pub(crate) mod outage;
pub(crate) mod placement;
pub(crate) mod proxy;
pub(crate) mod queue_budget;
mod shared_http;
mod ssh;
#[cfg(test)]
pub(crate) mod test_http;
mod tls;
mod wait_hint;

use crate::{
    caller_paths::{Caller, CALLER},
    config::BrokerTokenSource,
    motor::wait_cause::{LeaseWait, WaitCause},
    storage::Storage,
    transport::Channel,
    Config,
};
use ed25519_dalek::SigningKey;
use hmac::{Hmac, Mac};
use motor_lease::{LeaseRequest, Placement, ReattachRequest, ReleaseRequest, RequesterJwk};
use motor_protocol::{
    HostedTerminal, Outcome, Ran, RefusalReason, RunRequest, TerminalRecord, Uuid,
    REFUSAL_DETAIL_MAX_BYTES,
};
use placement::Lease;
use queue_budget::{QueueBudget, SavedBudget};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    path::{Component, Path},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
pub(crate) use wait_hint::{split_first_offer, WaitHint, PROJECT_FIRST_LABEL};
use wait_hint::{AccountLimit, BrokerQueue, OverflowLimits, ProjectOrder};

pub(crate) fn http_client_builder() -> reqwest::ClientBuilder {
    http_client_builder_via(proxy::for_reqwest())
}

fn http_client_builder_via(proxy: reqwest::Proxy) -> reqwest::ClientBuilder {
    const KEEPALIVE: Duration = Duration::from_secs(25);
    // Reqwest has no built-in TLS provider with these Cargo features and
    // panics without a process default. Library callers and tests can build
    // clients without running main.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    reqwest::Client::builder()
        .use_preconfigured_tls(broker_tls_config().clone())
        .http2_keep_alive_interval(KEEPALIVE)
        .http2_keep_alive_while_idle(false)
        // HTTP/1.1 has no protocol-level ping, so probe the underlying socket.
        .tcp_keepalive(KEEPALIVE)
        .tcp_keepalive_interval(KEEPALIVE)
        .proxy(proxy)
}

/// Whether this computer can reach overflow machines at all.
async fn ssh_reaches_overflow() -> bool {
    ssh::find_ssh().is_some() && proxy::ssh_is_direct().await
}

fn broker_tls_config() -> &'static rustls::ClientConfig {
    static CONFIG: std::sync::OnceLock<rustls::ClientConfig> = std::sync::OnceLock::new();
    CONFIG.get_or_init(|| {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut config = cortexkit_tls::client_config(provider)
            .expect("aws-lc-rs default provider supports default TLS versions");
        // Set TLS protocol negotiation (ALPN) explicitly because reqwest keeps
        // the supplied config unchanged.
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        config
    })
}

pub(crate) fn runner_refusal_code(reason: &RefusalReason, detail: Option<&str>) -> String {
    // Tenant admission rejects a Run whose resource claims disagree with its
    // lease as RequestRejected without detail. Other refusals describe their
    // own failure; a workspace or capacity error is not a claims mismatch.
    if *reason == RefusalReason::RequestRejected && detail.is_none() {
        "lease_mismatch".into()
    } else {
        String::from(reason.clone())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingStatus {
    #[default]
    Pending,
    Available,
    Unavailable,
}

/// What ck-motor knows about delivery of a hosted job's Run frame.
/// The store writes `false` for an unsent job. Reading that explicit value
/// after a restart proves the preceding process did not send Run; a missing
/// field provides no such evidence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RunDelivery {
    /// Run has not been sent by the process that owns this booking.
    #[default]
    Unsent,
    /// The preceding process persisted `false` before it stopped.
    RecoveredUnsent,
    /// The process committed to sending Run; the runner may have received it.
    Sent,
    /// The preceding process persisted `true` before it stopped.
    RecoveredSent,
    /// A legacy record did not persist a send marker.
    Unknown,
}

impl RunDelivery {
    const fn missing() -> Self {
        Self::Unknown
    }

    const fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }

    const fn is_sent(self) -> bool {
        matches!(self, Self::Sent | Self::RecoveredSent)
    }

    fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(if bool::deserialize(deserializer)? {
            Self::RecoveredSent
        } else {
            Self::RecoveredUnsent
        })
    }

    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(self.is_sent())
    }
}

pub(crate) struct AdmissionBinding {
    pub(crate) runner_id: Uuid,
    pub(crate) placement: Placement,
    pub(crate) endpoint: Option<String>,
    pub(crate) endpoint_spki_sha256: Option<String>,
    // After an interrupted upload, the caller can replay the old acceptance
    // even before we send Run to the replacement. It cannot prove that the
    // replacement accepted the job.
    pub(crate) prior_acceptance: Option<Box<motor_protocol::Accepted>>,
}

pub(crate) enum AdmissionRelease {
    Confirmed,
    AlreadyEnded,
    Unconfirmed,
    Admitted,
}

impl AdmissionBinding {
    pub(crate) fn from_lease(
        runner_id: Uuid,
        lease: &Lease,
        prior_acceptance: Option<motor_protocol::Accepted>,
    ) -> Self {
        Self {
            runner_id,
            placement: lease.placement.clone(),
            endpoint: Some(lease_endpoint(lease).to_owned()),
            endpoint_spki_sha256: Some(lease.endpoint_spki_sha256.clone()),
            prior_acceptance: prior_acceptance.map(Box::new),
        }
    }

    pub(crate) fn matches(&self, id: Uuid, route: &HostedJobState) -> bool {
        !self.placement.is_overflow()
            && route.run_sent()
            && route.runner_id(id) == self.runner_id
            && route.placement.as_ref() == Some(&self.placement)
            && route.endpoint == self.endpoint
            && route.endpoint_spki_sha256 == self.endpoint_spki_sha256
    }
}

fn lease_endpoint(lease: &Lease) -> &str {
    lease
        .ssh
        .as_ref()
        .map_or(&lease.endpoint, |ssh| &ssh.endpoint)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedJobState {
    /// Informational placement latency only. Recovery must not depend on it:
    /// an older client can drop this field when rewriting the store on rollback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) placement_wait_ms: Option<u64>,
    pub hosted_no_fallback: bool,
    pub hosted_code: Option<String>,
    pub placement: Option<Placement>,
    pub endpoint: Option<String>,
    pub endpoint_spki_sha256: Option<String>,
    pub max_runtime_s: Option<u64>,
    pub billed_vcpu_ms: Option<u64>,
    pub billing: BillingStatus,
    pub terminal: Option<TerminalRecord>,
    /// Exclusive end of the stream preceding the hosted terminal. Zero proves
    /// an empty stream; older stores and summary-only observations are unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) replay_end_seq: Option<u64>,
    /// Set when this process read an OutcomeUnknown terminal from the host or
    /// a status reply. The stored observation timestamp can't show that: older
    /// clients also stamp it on unknown summaries they made up themselves.
    /// Not persisted, so after a restart an unknown terminal counts as unproven
    /// until it is read again.
    #[serde(skip)]
    pub(crate) observed_unknown_terminal: bool,
    #[serde(default)]
    pub(crate) pending_finish: Option<placement::Finish>,
    /// Refused first-party bookings awaiting release, independent of the active
    /// lease. Older clients ignore this field on rollback; bookings they cannot
    /// recover remain held until the broker's expiry backstop releases them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) pending_releases: Vec<Uuid>,
    /// The preceding registered runner refused Run before admission. The current
    /// booking is unsent; this field preserves why it is waiting after restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) runner_full_rebook: bool,
    /// How often this job went back to the queue because its upload was cut
    /// while ck-motor kept running. Older clients ignore the field and can drop
    /// it on rollback, which only allows the job more attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) upload_rebooks: Option<u8>,
    /// What the job has spent of its queue-wait limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) queue_budget: Option<SavedBudget>,
    #[serde(default)]
    pub(crate) finish_done: bool,
    #[serde(default)]
    pub(crate) lease_attempted: bool,
    #[serde(default)]
    pub(crate) placement_attempts: u8,
    #[serde(default)]
    pub(crate) retry_iat: Option<u64>,
    #[serde(
        default,
        deserialize_with = "stored_lease_request",
        serialize_with = "store_lease_request"
    )]
    pub(crate) lease_request: Option<LeaseRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workspace_slot: Option<u8>,
    /// Keep the key beside the strict lease body so older clients can open the store.
    /// They retire unsent jobs on restart without requesting another lease; release
    /// only needs the lease job ID, not the queue key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) lease_queue_key: Option<String>,
    /// The host the broker must not place this job's lease on. Only a spill
    /// sets it, to the build server's host id; it is fixed when the route is
    /// created and copied into the stored lease body, so every re-request of
    /// the job repeats it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) avoid_host: Option<String>,
    /// The job was sent straight to a hosted lease by a direct caller's
    /// `ck motor run --hosted`, to test the hosted path. Its lease is not
    /// retried for capacity and the job never falls back to the build server.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) hosted_test: bool,
    /// Keep operator placement across retries without adding a member to the
    /// stored lease body that older clients decode with a strict schema.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) boat_only: bool,
    /// A pinned hosted route. Keep the serialized field name so older modules
    /// continue to enforce this route's placement and no-overflow rules.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) repository_routed: bool,
    /// The pinned placement, persisted before leasing with its original field name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) repository_placement_hint: Option<Placement>,
    /// Selected by the global fleet route. Persist alongside pinned routing
    /// so capacity waits and pre-Run correction survive configuration changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) fleet_routed: bool,
    /// Gate and outbound-network fleet jobs cannot run on Boat. Store the restriction
    /// before requesting a lease so retries and restarts keep the same policy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) fleet_no_spill: bool,
    /// Legacy same-lease replacement history. A fresh booking clears it because
    /// host exclusions belong to the retired lease job ID, not the caller ID.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) replacement_hosts: std::collections::BTreeSet<String>,
    /// Written as `true` before sending Run. Distinguish an explicit stored
    /// boolean read on recovery from a live route or a legacy missing record.
    #[serde(
        rename = "run_sent",
        default = "RunDelivery::missing",
        skip_serializing_if = "RunDelivery::is_unknown",
        deserialize_with = "RunDelivery::deserialize",
        serialize_with = "RunDelivery::serialize"
    )]
    pub(crate) run_delivery: RunDelivery,
    /// Run asked for the returned files in pieces, as today's callers do. The server
    /// keeps those for whoever attaches. A server that sends them whole in one
    /// record sends them for ck-motor to store.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) returns_in_pieces: bool,
    /// Preserve the first runner timestamp across detach and restart so a
    /// synthesized terminal can report elapsed time without guessing from Run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) started_at_ms: Option<u64>,
    pub(crate) broker_url: String,
    pub(crate) token_source: BrokerTokenSource,
}
/// The runner proves that nothing started because the bundle upload was cut.
fn reports_cut_upload(terminal: &TerminalRecord) -> bool {
    terminal.ran == Some(Ran::None)
        && matches!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::TransferInterrupted,
            }
        )
}
/// Keep wire-only additions on the route, so older clients can still decode
/// the strict lease body when opening a journal or checkpoint.
fn store_lease_request<S: serde::Serializer>(
    request: &Option<LeaseRequest>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut stored = request.clone();
    if let Some(body) = &mut stored {
        body.placement = None;
        body.queue_key = None;
        body.wait_s = None;
    }
    stored.serialize(serializer)
}

/// Older bodies lack `avoid_host`; default only that member so one legacy job
/// does not make the whole store unreadable.
fn stored_lease_request<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<LeaseRequest>, D::Error> {
    let Some(mut body) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if let Some(fields) = body.as_object_mut() {
        fields
            .entry("avoid_host")
            .or_insert(serde_json::Value::Null);
    }
    serde_json::from_value(body)
        .map(Some)
        .map_err(serde::de::Error::custom)
}
impl HostedJobState {
    pub(crate) fn run_sent(&self) -> bool {
        self.run_delivery.is_sent()
    }

    pub(crate) fn run_proven_unsent(&self) -> bool {
        matches!(
            self.run_delivery,
            RunDelivery::Unsent | RunDelivery::RecoveredUnsent
        )
    }

    pub(crate) fn mark_run_sent(&mut self) {
        self.run_delivery = RunDelivery::Sent;
        self.runner_full_rebook = false;
    }

    pub(crate) fn can_recover_sent_upload(&self) -> bool {
        self.started_at_ms.is_none()
            && match self.run_delivery {
                // An acknowledged cancel owns the outcome of a job this process sent.
                RunDelivery::Sent => self.terminal.is_none(),
                RunDelivery::RecoveredSent => {
                    self.terminal.is_none() || self.awaiting_cancel_terminal()
                }
                _ => false,
            }
    }

    pub(crate) fn interrupted_upload(&self, terminal: &TerminalRecord) -> bool {
        self.can_recover_sent_upload() && reports_cut_upload(terminal)
    }

    /// Whether the runner's `terminal` reports an upload that ended because the
    /// caller cancelled the job. ck-motor stops sending the bundle once a cancel
    /// is recorded, and the runner can then report the cut stream instead of
    /// the cancel that caused it. `cancel_pending` is the job's stored cancel,
    /// which an acknowledgment replaces with a mark on this route.
    pub(crate) fn upload_cut_by_cancel(
        &self,
        terminal: &TerminalRecord,
        cancel_pending: bool,
    ) -> bool {
        if self.started_at_ms.is_some() || !reports_cut_upload(terminal) {
            return false;
        }
        match self.terminal.as_ref().filter(|_| self.has_real_terminal()) {
            // A replay repeats the recorded result: a cancel that arrives after
            // the job ended must not change it.
            Some(recorded) => {
                recorded.outcome == Outcome::Cancelled && recorded.ran == Some(Ran::None)
            }
            None => cancel_pending || self.cancel_settlement_ready(),
        }
    }

    /// Interpret a runner terminal using the saved route and the job's stored
    /// cancel. A synthesized summary cannot prove what the runner emitted or
    /// why a connection ended.
    pub(crate) fn received_terminal(
        &self,
        mut terminal: TerminalRecord,
        cancel_pending: bool,
    ) -> TerminalRecord {
        if self.upload_cut_by_cancel(&terminal, cancel_pending) {
            // The runner's detail stays, so logs still show how the upload ended.
            terminal.outcome = Outcome::Cancelled;
            return terminal;
        }
        let connection_loss = match &terminal.outcome {
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::TransferInterrupted,
            } => true,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::Unknown(code),
            } => {
                code == "internal_failure"
                    && terminal.refusal_detail.as_deref()
                        == Some("execution ended before Run delivery")
            }
            _ => false,
        };
        if self.run_delivery == RunDelivery::RecoveredUnsent
            && self.started_at_ms.is_none()
            && terminal.ran == Some(Ran::None)
            && connection_loss
        {
            terminal.outcome = Outcome::RefusedBeforeStart {
                reason: RefusalReason::LostToRestart,
            };
        }
        if self.run_delivery == RunDelivery::RecoveredSent
            && self.started_at_ms.is_none()
            && reports_cut_upload(&terminal)
        {
            let outcome = Outcome::RefusedBeforeStart {
                reason: RefusalReason::LostToRestart,
            };
            let mut detail =
                "ck-motor restarted before this job's upload finished; the command never started"
                    .to_owned();
            if let Some(host_detail) = &terminal.refusal_detail {
                detail.push_str(": ");
                detail.push_str(host_detail);
            }
            let detail = crate::motor::bounded_detail(detail);
            // Keep a refusal already recorded by the preceding process as-is.
            // If it was relabeled during recovery, replay that same interpretation.
            if !self.has_real_terminal()
                || self.terminal.as_ref().is_some_and(|stored| {
                    stored.outcome == outcome && stored.refusal_detail.as_ref() == Some(&detail)
                })
            {
                terminal.outcome = outcome;
                terminal.refusal_detail = Some(detail);
            }
        }
        if terminal.last_seq().is_none()
            && terminal.ran != Some(motor_protocol::Ran::None)
            && !matches!(
                terminal.outcome,
                motor_protocol::Outcome::RefusedBeforeStart { .. }
                    | motor_protocol::Outcome::HistoryExpired
            )
        {
            if let Some(last_seq) = self.replay_end_seq.and_then(|end| end.checked_sub(1)) {
                return terminal.with_last_seq(last_seq);
            }
        }
        terminal
    }

    pub(crate) fn needs_output_replay(&self, cursor: u64) -> bool {
        cursor != u64::MAX
            && !(self.terminal.is_some() && !self.has_real_terminal())
            && self.replay_end_seq.is_none_or(|end| cursor < end)
    }
    pub(crate) fn elapsed_ms(&self) -> u64 {
        self.started_at_ms.map_or(0, |started| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX);
            now.saturating_sub(started)
        })
    }
    /// The runner and broker use the current booking's ID. The caller keeps
    /// its original ID even when a refused booking needed a fresh lease.
    pub(crate) fn runner_id(&self, caller: Uuid) -> Uuid {
        self.lease_request
            .as_ref()
            .and_then(|request| Uuid::parse_str(&request.job_id).ok())
            .unwrap_or(caller)
    }
    pub(crate) fn awaiting_cancel_terminal(&self) -> bool {
        self.terminal
            .as_ref()
            .is_some_and(|t| t.refusal_detail.as_deref() == Some(CANCEL_ACKNOWLEDGED))
    }
    pub(crate) fn cancel_settlement_ready(&self) -> bool {
        self.awaiting_cancel_terminal()
            || self
                .pending_finish
                .as_ref()
                .is_some_and(|finish| finish.outcome == "cancelled")
    }
    pub(crate) fn recovering_recorded_unknown(&self) -> bool {
        !self.cancel_settlement_ready()
            && self.terminal.as_ref().is_some_and(|terminal| {
                matches!(terminal.outcome, motor_protocol::Outcome::OutcomeUnknown)
                    && !self.observed_unknown_terminal
            })
    }
    pub(crate) fn has_real_terminal(&self) -> bool {
        self.terminal.as_ref().is_some_and(|terminal| {
            !matches!(terminal.outcome, motor_protocol::Outcome::OutcomeUnknown)
                || self.observed_unknown_terminal
        })
    }
    pub(crate) fn booked_or_attempted(&self) -> bool {
        self.lease_attempted
            || self.placement.is_some()
            || self.placement_attempts > 0
            || self.retry_iat.is_some()
            || self.run_sent()
            || self.pending_finish.is_some()
    }

    pub(crate) fn host_deadline_s(&self) -> Option<u64> {
        if !self.run_sent() || !self.placement.as_ref()?.is_overflow() {
            return None;
        }
        self.reattach_deadline_s()
    }

    pub(crate) fn reattach_deadline_s(&self) -> Option<u64> {
        if !self.run_sent() {
            return None;
        }
        // Run is recorded only after its token's issue time is durable.
        // Attach refreshes neither that time nor the original request limit.
        // The requested limit is conservative if the broker granted less time.
        Some(
            self.retry_iat?
                .saturating_add(
                    self.lease_request
                        .as_ref()
                        .map(|r| r.timeout_s)
                        .or(self.max_runtime_s)?,
                )
                .saturating_add(HOST_LOST_GRACE_S),
        )
    }

    pub(crate) fn needs_cleanup(&self) -> bool {
        !self.pending_releases.is_empty()
            || (self.booked_or_attempted() || self.lease_request.is_some())
                && !self.settlement_done()
    }

    pub(crate) fn settlement_done(&self) -> bool {
        self.pending_finish.is_none()
            && if self.run_sent() {
                self.terminal.is_some()
                    && self.billing != BillingStatus::Pending
                    && (self.finish_done
                        || self.placement.as_ref().is_none_or(|p| !p.is_overflow()))
            } else {
                self.finish_done
            }
    }
    pub(crate) fn capacity_routed(&self) -> bool {
        self.repository_routed || self.fleet_routed
    }
    pub(crate) fn new(config: &Config) -> Self {
        Self {
            broker_url: effective_broker_url(config).into(),
            token_source: config.broker_token_source,
            ..Self::default()
        }
    }
    pub(crate) fn lease(&mut self, lease: &Lease) {
        self.placement = Some(lease.placement.clone());
        self.endpoint = Some(lease_endpoint(lease).to_owned());
        self.endpoint_spki_sha256 = Some(lease.endpoint_spki_sha256.clone());
        self.max_runtime_s = Some(lease.max_s);
    }
    pub(crate) fn settled(&mut self, terminal: HostedTerminal) {
        self.billed_vcpu_ms = Some(terminal.billed_vcpu_ms);
        self.max_runtime_s = Some(terminal.max_runtime_s);
        self.billing = BillingStatus::Available;
    }
    pub fn billed_line(&self) -> String {
        billed_line(self.billed_vcpu_ms, self.billing)
    }
}

fn billed_line(billed_vcpu_ms: Option<u64>, billing: BillingStatus) -> String {
    match billed_vcpu_ms {
        Some(ms) => format!("billed: {}.{:03} vCPU-s", ms / 1000, ms % 1000),
        None => format!(
            "billed: {}",
            if billing == BillingStatus::Unavailable {
                "unavailable"
            } else {
                "pending"
            }
        ),
    }
}

fn effective_broker_url(config: &Config) -> &str {
    config.broker_url.as_deref().unwrap_or(motor_lease::ISSUER)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Vault(crate::hosted_salt::Failure),
    Shutdown,
    Cancelled,
    Auth,
    /// An attach token was issued, but the host explicitly refused it as auth.
    AttachAuth,
    Expired,
    Spki,
    SshKey,
    Provisioning(u64),
    ReplacePending(u64),
    SandboxLost,
    BrokerRefused,
    HostFull,
    BoatHostFull,
    Capacity,
    NoCapacity(u64),
    WorkspaceBusy(u64),
    /// No registered host can fit the job; valid broker limits are retained.
    NoHostFits(Option<u64>, Option<u64>, Option<RequestField>),
    /// The broker refused a new lease with 403 `account_closed`: the hosted
    /// account was closed for good, so no job of it may run anywhere. Final:
    /// never retried, never sent back to the build server, never run locally.
    AccountClosed,
    BoatOnlyNotAllowed,
    InternalFailure,
    /// The host refused the lease because its disk is full. It recorded
    /// nothing and no runner saw the job, so this attempt never started it
    /// and the job may be placed elsewhere.
    StorageFull,
    Connect,
    Broker,
    /// The broker serves no ck-motor as old as this one, or answered in a form that
    /// it doesn't know. The same request gets the same answer.
    ClientTooOld,
    /// A broker connection failed or timed out, rather than refusing the request.
    BrokerTransport,
    /// A reattach returned 404 job_unknown, which can also mean provisioning.
    ReattachUnknown,
    NoTimeout,
    Short,
    Path,
    Admitted,
    Finished,
    Rejected,
    Released,
    NotGranted,
    Budget,
    NoCredit,
    /// A fresh lease was issued this many minutes ahead of this computer's clock.
    ClockBehind(u64),
    Platform {
        reason: Option<RequestField>,
        max_vcpus: Option<u64>,
        max_mem_mib: Option<u64>,
    },
    AccountNotFound,
    AccountAuthRequired,
    AccountTransient(Option<u64>),
    AccountPermanent,
    AccountInvalid,
    /// The lease body breaks CLOUD's lease schema, so the broker would refuse
    /// it, or did, with 400 `bad_request`. Carries the offending body member
    /// when ck-motor found it before sending or the broker named a safe field
    /// in its refusal. Nothing was booked either way.
    RequestInvalid(Option<RequestField>),
}

/// A bounded broker field name or reason safe to put in refusal details.
/// Inline storage keeps lease errors copyable without retaining reply bodies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RequestField {
    bytes: [u8; 64],
    len: u8,
}
impl RequestField {
    fn new(field: &str) -> Option<Self> {
        if field.len() > 64 || !field.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return None;
        }
        let mut bytes = [0; 64];
        bytes[..field.len()].copy_from_slice(field.as_bytes());
        Some(Self {
            bytes,
            len: field.len() as u8,
        })
    }
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).expect("validated ASCII field")
    }
}
const MIN_PROVISIONING_RETRY_MS: u64 = 1_000;
const MAX_PROVISIONING_RETRY_MS: u64 = 30_000;
pub(crate) const BROKER_TRANSPORT_BUDGET: Duration = Duration::from_secs(60);
// The broker holds a claimed Boat start for up to 12 minutes: six while the
// start waits its turn, and six more from the moment it is sent.
const BOAT_PROVISIONING_WINDOW: Duration = Duration::from_secs(720);
/// How long a repository-routed job waits before asking again after the
/// granted host refused it as full. The host sends no Retry-After, and its
/// slots free as soon as a running job ends, so this is shorter than the
/// broker's usual 5-second `no_capacity` wait.
const HOST_FULL_RETRY_MS: u64 = 2_000;
/// The longest pause between two connections to a server that can't be reached.
const MAX_CONNECT_PAUSE: Duration = Duration::from_secs(4);
/// What a lease keeps of its lifetime for the work between the connection and
/// Run. The server ends a connection on which no Run arrives in time.
const RUN_RESERVE: Duration = Duration::from_secs(120);
/// What Run itself may need to reach the server, whose clock can also be ahead.
const RUN_MARGIN: Duration = Duration::from_secs(15);
pub(crate) const HOST_LOST_GRACE_S: u64 = 600;
pub(crate) const CANCEL_ACKNOWLEDGED: &str = "hosted_cancel_acknowledged: awaiting runner terminal";
pub(crate) const LEASE_WAIT_LABEL: &str = "a free Linux server";
pub(crate) const MACOS_LEASE_WAIT_LABEL: &str = "a free macOS server";
pub(crate) const WINDOWS_LEASE_WAIT_LABEL: &str = "a free Windows server";
pub(crate) const WORKSPACE_BUSY_LABEL: &str = "an earlier job on this checkout";
/// Status `waiting_on` while ck-motor has lost its host connection for a
/// placed job and keeps reopening it.
pub(crate) const RECONNECTING_LABEL: &str = "reconnecting to the server";
/// Status `waiting_on` and progress detail while a job waits for a server
/// again because its upload was cut before the command started.
pub(crate) const CUT_UPLOAD_LABEL: &str = "upload was cut; asking for a server again";
fn bounded_provisioning_retry_ms(ms: u64) -> u64 {
    ms.clamp(MIN_PROVISIONING_RETRY_MS, MAX_PROVISIONING_RETRY_MS)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProvisioningReply {
    status: String,
    retry_after_ms: u64,
}

fn no_host_fits_limits(
    vcpus: Option<u64>,
    memory_mib: Option<u64>,
    reason: Option<RequestField>,
) -> Option<String> {
    let capacity = match (vcpus, memory_mib) {
        (Some(vcpus), Some(memory)) => format!("{vcpus} vCPUs and {} GiB memory", memory / 1024),
        (Some(vcpus), None) => format!("{vcpus} vCPUs"),
        (None, Some(memory)) => format!("{} GiB memory", memory / 1024),
        (None, None) => return None,
    };
    // The broker's figures are per-job maxima, independent of the room free
    // right now: across the eligible servers, or for this account's builds.
    let job = match reason {
        Some(reason) if reason.as_str() == "account_limit" => "a job of this account",
        _ => "a job",
    };
    Some(format!("{job} may ask for at most {capacity}"))
}

impl Error {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Vault(crate::hosted_salt::Failure::Unavailable) => "hosted_vault_unavailable",
            Self::Vault(crate::hosted_salt::Failure::Locked) => "hosted_vault_locked",
            Self::Vault(crate::hosted_salt::Failure::TooOld) => "hosted_vault_too_old",
            Self::Vault(crate::hosted_salt::Failure::NotAttested) => "hosted_vault_not_attested",
            Self::Vault(crate::hosted_salt::Failure::Mismatch) => "hosted_vault_mismatch",
            Self::Shutdown => "hosted_shutdown",
            Self::Cancelled => "hosted_cancelled",
            Self::Auth | Self::AttachAuth => "hosted_auth",
            Self::Expired => "hosted_expired",
            Self::Spki => "hosted_spki_mismatch",
            Self::SshKey => "hosted_ssh_host_key_mismatch",
            Self::Provisioning(_) => "hosted_provisioning",
            Self::ReplacePending(_) => "hosted_replace_pending",
            Self::SandboxLost => "hosted_sandbox_lost",
            Self::BrokerRefused => "hosted_broker_refused",
            Self::ClientTooOld => "hosted_client_too_old",
            Self::HostFull | Self::BoatHostFull => "hosted_host_full",
            Self::Capacity | Self::NoCapacity(_) | Self::WorkspaceBusy(_) => "hosted_capacity",
            Self::NoHostFits(..) => "hosted_no_host_fits",
            Self::AccountClosed => "hosted_account_closed",
            Self::BoatOnlyNotAllowed => "boat_only_not_allowed",
            Self::InternalFailure => "hosted_internal_failure",
            Self::StorageFull => "hosted_storage_full",
            Self::Connect => "hosted_connect_failed",
            Self::Broker | Self::BrokerTransport | Self::ReattachUnknown => {
                "hosted_broker_unreachable"
            }
            Self::NoTimeout => "hosted_no_timeout",
            Self::Short => "hosted_max_s_too_short",
            Self::Path => "hosted_path_outside_roots",
            Self::Admitted => "hosted_job_admitted",
            Self::Finished => "hosted_job_finished",
            Self::Rejected => "lease_mismatch",
            Self::Released => "hosted_job_released",
            Self::NotGranted => "hosted_not_granted",
            Self::Budget => "hosted_budget_exhausted",
            Self::NoCredit => "hosted_no_credit",
            Self::ClockBehind(_) => "hosted_clock_behind",
            Self::Platform { .. } => "hosted_platform_unsupported",
            Self::AccountNotFound => "hosted_account_not_found",
            Self::AccountAuthRequired => "hosted_account_auth_required",
            Self::AccountTransient(_) => "hosted_account_transient",
            Self::AccountPermanent => "hosted_account_permanent",
            Self::AccountInvalid => "hosted_account_invalid",
            Self::RequestInvalid(_) => "hosted_request_invalid",
        }
    }
    pub(crate) fn reason(self) -> RefusalReason {
        match self {
            Self::Vault(
                crate::hosted_salt::Failure::TooOld
                | crate::hosted_salt::Failure::NotAttested
                | crate::hosted_salt::Failure::Locked,
            ) => RefusalReason::RunnerAuthenticationFailed,
            Self::Vault(_) => RefusalReason::Unreachable,
            Self::Auth
            | Self::AttachAuth
            | Self::ClockBehind(_)
            | Self::Expired
            | Self::Spki
            | Self::SshKey
            | Self::AccountNotFound
            | Self::AccountAuthRequired
            | Self::AccountPermanent
            | Self::AccountInvalid => RefusalReason::RunnerAuthenticationFailed,
            Self::HostFull
            | Self::BoatHostFull
            | Self::Capacity
            | Self::NoCapacity(_)
            | Self::WorkspaceBusy(_)
            | Self::StorageFull => RefusalReason::RunnerFull,
            Self::Connect
            | Self::Broker
            | Self::BrokerTransport
            | Self::ReattachUnknown
            | Self::AccountTransient(_)
            | Self::ReplacePending(_)
            | Self::Provisioning(_) => RefusalReason::Unreachable,
            Self::Platform { .. } => RefusalReason::PlatformUnsupported,
            // RequestRejected tells the caller to avoid the request rather
            // than repeat it, which is what a closed account needs.
            Self::AccountClosed => RefusalReason::RequestRejected,
            _ => RefusalReason::RequestRejected,
        }
    }
    pub(crate) fn detail(self) -> String {
        if let Self::Vault(failure) = self {
            let detail = match failure {
                crate::hosted_salt::Failure::Unavailable => {
                    "the vault is unavailable for hosted placement"
                }
                crate::hosted_salt::Failure::Locked => {
                    "the vault is locked since this computer started; run `ck auth unlock`"
                }
                crate::hosted_salt::Failure::TooOld => {
                    "the vault is too old for module secrets; update claustrum"
                }
                crate::hosted_salt::Failure::NotAttested => {
                    "the vault didn't accept ck-motor as its own module"
                }
                crate::hosted_salt::Failure::Mismatch => {
                    "the placement key read back from the vault did not match the one written"
                }
            };
            format!("{}: {detail}", self.code())
        } else if self == Self::AccountNotFound {
            format!(
                "{}: {}",
                self.code(),
                crate::causes::ACCOUNT_PERMISSION_MESSAGE
            )
        } else if self == Self::AccountAuthRequired {
            format!("{}: a person must run `ck account login`", self.code())
        } else if self == Self::ClientTooOld {
            format!(
                "{}: this ck-motor is too old for the build servers; run `ck upgrade`",
                self.code()
            )
        } else if self == Self::AccountClosed {
            format!("{}: hosted account closed", self.code())
        } else if self == Self::Budget {
            format!("{}: this account has used up its build budget", self.code())
        } else if self == Self::NoCredit {
            format!(
                "{}: this account's CortexKit credit is used up, so it can't start new builds until it has credit again",
                self.code()
            )
        } else if let Self::ClockBehind(minutes) = self {
            let unit = if minutes == 1 { "minute" } else { "minutes" };
            format!(
                "{}: this computer's clock is about {minutes} {unit} behind; set it to the right time, then start the job again",
                self.code()
            )
        } else if self == Self::BoatHostFull {
            format!("{}; spill_attempted={}", self.code(), self.code())
        } else if let Self::NoHostFits(vcpus, memory_mib, reason) = self {
            let mut detail = match no_host_fits_limits(vcpus, memory_mib, reason) {
                Some(limits) => format!("{}: {limits}", self.code()),
                None => self.code().into(),
            };
            if let Some(reason) = reason {
                detail.push_str(&format!("; reason={}", reason.as_str()));
            }
            detail
        } else if let Self::Platform {
            reason,
            max_vcpus,
            max_mem_mib,
        } = self
        {
            let mut detail = self.code().to_owned();
            if let Some(reason) = reason {
                detail.push_str(&format!(": {}", reason.as_str()));
            }
            if let Some(vcpus) = max_vcpus {
                detail.push_str(&format!("; max_vcpus={vcpus}"));
            }
            if let Some(memory) = max_mem_mib {
                detail.push_str(&format!("; max_mem_mib={memory}"));
            }
            detail
        } else if let Some(field) = self.request_field() {
            format!("{}: {field}", self.code())
        } else {
            self.code().into()
        }
    }

    fn lease_wait(self, target: &str, hint: WaitHint) -> Option<LeaseWait> {
        let wait = |cause, mut text: String| {
            hint.append_wait(&mut text, usize::MAX);
            Some(LeaseWait { cause, text })
        };
        let reason: String = match self {
            Self::WorkspaceBusy(_) => {
                return wait(WaitCause::Checkout, WORKSPACE_BUSY_LABEL.to_owned());
            }
            Self::NoHostFits(vcpus, memory_mib, reason) => {
                no_host_fits_limits(vcpus, memory_mib, reason)
                    .unwrap_or_else(|| "no server can fit this job".into())
            }
            Self::Capacity | Self::NoCapacity(_) => {
                if let Some(text) = hint.project_first() {
                    return wait(WaitCause::ProjectFirst, text);
                }
                hint.account_limit.map_or_else(
                    || "the broker has no free capacity".into(),
                    AccountLimit::text,
                )
            }
            Self::HostFull => "the server is full".into(),
            Self::StorageFull => "the server's disk is full".into(),
            _ => return None,
        };
        wait(WaitCause::Capacity, format!("{target} ({reason})"))
    }
    fn request_field(&self) -> Option<&str> {
        match self {
            Self::RequestInvalid(Some(field)) => Some(field.as_str()),
            _ => None,
        }
    }
    /// [`Self::detail`], followed by the broker's own error code when it
    /// sent one, as `hosted_capacity: broker no_capacity`.
    pub(crate) fn detail_with_broker_code(self, broker_code: Option<&str>) -> String {
        match broker_code {
            Some(code) => format!("{}: broker {code}", self.detail()),
            None => self.detail(),
        }
    }
    /// There is no account token now, but there may be one later without another
    /// sign-in. A job that waits in line waits this out.
    pub(crate) fn no_token_yet(&self) -> bool {
        matches!(
            self,
            Self::AccountTransient(_) | Self::Vault(crate::hosted_salt::Failure::Locked)
        )
    }
    pub(crate) fn retry_after_ms(self) -> Option<u64> {
        match self {
            Self::AccountTransient(delay) => delay,
            Self::Provisioning(delay)
            | Self::NoCapacity(delay)
            | Self::WorkspaceBusy(delay)
            | Self::ReplacePending(delay) => Some(delay),
            _ => None,
        }
    }
    fn replaceable(self) -> bool {
        matches!(
            self,
            Self::HostFull | Self::Capacity | Self::StorageFull | Self::Connect
        )
    }
    fn from_host(reason: &str) -> Self {
        match reason {
            "host_full" => Self::HostFull,
            "capacity" => Self::Capacity,
            "internal_failure" => Self::InternalFailure,
            "storage_full" => Self::StorageFull,
            "expired" => Self::Expired,
            _ => Self::Auth,
        }
    }
}

pub(crate) fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
/// Linux jobs use the x86-64 hosted toolchain independently of the caller's CPU.
fn lease_platform(platform: Option<&motor_protocol::Platform>) -> Result<&'static str, Error> {
    match platform {
        None | Some(motor_protocol::Platform::Linux) => Ok("linux-x64"),
        Some(motor_protocol::Platform::Macos) => Ok("macos-arm64"),
        Some(motor_protocol::Platform::Windows) => Ok("windows-x64"),
        _ => Err(Error::Rejected),
    }
}
/// CLOUD's inclusive bounds on a lease body's `timeout_s` (seconds) and
/// `vcpus`. A body outside them is refused with 400 `bad_request`.
const LEASE_TIMEOUT_S: std::ops::RangeInclusive<u64> = 10..=21600;
pub(crate) const BOAT_MAX_TIMEOUT_S: u64 = 7200;
const LEASE_VCPUS: std::ops::RangeInclusive<u32> = 1..=64;
const FIXED_VM_VCPUS: u32 = 4;
/// The macOS job VM has one size, so a lease always asks for exactly that.
const MACOS_MEMORY_MIB: u64 = motor_protocol::macos_vm::MEMORY_MIB;
/// The smallest and the largest memory a Windows job VM can be installed with.
const WINDOWS_MEMORY_MIB: std::ops::RangeInclusive<u64> = 8192..=16384;

pub(crate) fn fixed_vm(platform: Option<&motor_protocol::Platform>) -> bool {
    matches!(
        platform,
        Some(motor_protocol::Platform::Macos | motor_protocol::Platform::Windows)
    )
}

/// The vCPU count a lease for `request` asks for.
pub(crate) fn lease_vcpus(request: &RunRequest) -> u32 {
    if fixed_vm(request.platform.as_ref()) {
        FIXED_VM_VCPUS
    } else {
        request.weight_hint.unwrap_or(2)
    }
}
pub(crate) fn validate(request: &RunRequest) -> Result<(), Error> {
    if request.timeout.is_none_or(|s| s == 0) {
        return Err(Error::NoTimeout);
    }
    // Fields of the lease body that come straight from the request. A job
    // whose lease the broker would refuse never spills, and a job
    // routed to hosted is refused naming the field instead of sending it.
    if !request
        .timeout
        .is_some_and(|s| LEASE_TIMEOUT_S.contains(&s))
    {
        return Err(Error::RequestInvalid(RequestField::new("timeout_s")));
    }
    if fixed_vm(request.platform.as_ref()) {
        // Any vCPU count is accepted: the job runs on the machine's fixed VM
        // and the lease asks for that VM's size (`lease_vcpus`), as the direct
        // macOS and Windows runners did. Memory is still refused above the
        // largest VM, because a job that needs more would run out of it.
        let max_memory = if request.platform == Some(motor_protocol::Platform::Windows) {
            *WINDOWS_MEMORY_MIB.end()
        } else {
            MACOS_MEMORY_MIB
        };
        if request.memory_mib.is_some_and(|mib| mib > max_memory) {
            return Err(Error::RequestInvalid(RequestField::new("memory_mib")));
        }
    } else {
        if !LEASE_VCPUS.contains(&lease_vcpus(request)) {
            return Err(Error::RequestInvalid(RequestField::new("vcpus")));
        }
        if request
            .memory_mib
            .is_some_and(|mib| mib == 0 || mib > motor_protocol::MEMORY_MAX_MIB || mib % 1024 != 0)
        {
            return Err(Error::RequestInvalid(RequestField::new("memory_mib")));
        }
    }
    match refused_path(request, CALLER) {
        Some(_) => Err(Error::Path),
        None => Ok(()),
    }
}
/// The first folder of `request` that runners cannot recreate, and what to do.
fn refused_path(request: &RunRequest, caller: Caller) -> Option<String> {
    [
        ("workspace_key", &request.workspace_key),
        ("repository_root", &request.repository_root),
        ("cwd", &request.cwd),
    ]
    .into_iter()
    .chain(request.siblings.iter().map(|path| ("sibling", path)))
    .find_map(|(field, path)| {
        let refusal = |path: &str| match caller.wire_path(path) {
            Ok(path) if allowed_path(Path::new(&*path)) => None,
            Ok(_) => Some(PATH_REMEDY.to_owned()),
            Err(why) => Some(why.to_string()),
        };
        let remedy = refusal(path).or_else(|| {
            // A drive letter or a symlink can lead to a folder elsewhere.
            refusal(
                &crate::local_files::canonicalize(path)
                    .ok()?
                    .to_string_lossy(),
            )
        })?;
        Some(match caller {
            Caller::Same => format!("{field}={path:?}: {remedy}"),
            Caller::Windows => format!("{path}: {remedy}"),
        })
    })
}
/// The form of a canonical path that the broker's folder hashes are made from:
/// the name that runners know.
fn broker_path(path: &str, caller: Caller) -> Result<std::borrow::Cow<'_, str>, Error> {
    caller.wire_path(path).map_err(|_| Error::Path)
}
const PATH_REMEDY: &str =
    "use a path under /Users or /home, including its symlink target, without '..'";
pub(crate) fn validation_detail(request: &RunRequest, error: Error, caller: Caller) -> String {
    let macos = request.platform == Some(motor_protocol::Platform::Macos);
    let windows = request.platform == Some(motor_protocol::Platform::Windows);
    let remedy = match error {
        Error::NoTimeout => "timeout_s: set a timeout in 10..=21600 seconds".into(),
        Error::RequestInvalid(Some(field)) if field.as_str() == "timeout_s" => {
            "set timeout_s in 10..=21600 seconds".into()
        }
        Error::RequestInvalid(Some(field)) if macos && field.as_str() == "memory_mib" => {
            format!("macOS supports memory_mib at most {MACOS_MEMORY_MIB} MiB")
        }
        Error::RequestInvalid(Some(field)) if windows && field.as_str() == "memory_mib" => {
            format!(
                "Windows supports memory_mib at most {} MiB",
                WINDOWS_MEMORY_MIB.end()
            )
        }
        Error::RequestInvalid(Some(field)) if field.as_str() == "vcpus" => {
            format!(
                "set vcpus in {}..={}",
                LEASE_VCPUS.start(),
                LEASE_VCPUS.end()
            )
        }
        Error::RequestInvalid(Some(field)) if field.as_str() == "memory_mib" => format!(
            "memory_mib={}: set whole GiB (a multiple of 1024 MiB), at most 262144 MiB",
            request.memory_mib.unwrap_or_default()
        ),
        Error::Path => refused_path(request, caller).unwrap_or_else(|| PATH_REMEDY.into()),
        _ => return error.detail(),
    };
    format!("{}; {remedy}", error.detail())
}
fn allowed_path(path: &Path) -> bool {
    (path.starts_with("/Users") || path.starts_with("/home"))
        && !path.components().any(|c| matches!(c, Component::ParentDir))
}
/// `path` must already have its symlinks resolved, so that every spelling of a
/// checkout hashes alike.
pub(crate) fn keyed_hash(salt: &[u8; 32], domain: &str, path: &str) -> String {
    keyed_hash_input(salt, &format!("{domain}\n{path}"))
}
fn keyed_hash_input(salt: &[u8; 32], input: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(salt).expect("HMAC accepts a 32-byte key");
    mac.update(input.as_bytes());
    motor_lease::base64url(&mac.finalize().into_bytes())
}

#[cfg(test)]
fn validate_replacement(
    previous: &Lease,
    next: &Lease,
    replaced_hosts: &std::collections::BTreeSet<String>,
) -> Result<(), Error> {
    if next.lease_id != previous.lease_id
        || next.job_id != previous.job_id
        || next.max_s != previous.max_s
        || next.reserved_vcpu_ms != previous.reserved_vcpu_ms
        || next.placement.host == previous.placement.host
        || replaced_hosts.contains(&next.placement.host)
        || next.placement.is_overflow()
        || next.ssh.is_some()
    {
        return Err(Error::Auth);
    }
    Ok(())
}

/// The first leased resource whose token claim differs from what ck-motor
/// requested, as (field, expected, actual). A first-party host's token states
/// the broker-raised statement when memory was specified. Otherwise its memory
/// must pass [`motor_lease::first_party_mem_mib_accepted`]; the host also checks
/// its own tenant's ceiling. A Boat token states
/// the whole sandbox's usable memory, which must lie in
/// [`motor_lease::boat_memory_range`] and be at least the memory the job
/// stated. Each check is the one the host or in-sandbox endpoint also applies,
/// except that last one: the token doesn't carry the stated memory, so only
/// ck-motor can compare against it.
fn resource_mismatch(
    claims: &motor_lease::Claims,
    body: &LeaseRequest,
    boat: bool,
) -> Option<(&'static str, String, String)> {
    let (memory_ok, expected) = if boat {
        let range = motor_lease::boat_memory_range(body.vcpus);
        (
            range.contains(&claims.mem_mib) && body.mem_mib.is_none_or(|mib| claims.mem_mib >= mib),
            format!("{}..={}", range.start(), range.end()),
        )
    } else if matches!(body.platform.as_str(), "macos-arm64" | "windows-x64") {
        // A fixed-size VM lease reserves the requested size, not a Linux memory limit.
        (
            body.mem_mib == Some(claims.mem_mib),
            body.mem_mib
                .map_or_else(|| "explicit VM memory".into(), |mib| mib.to_string()),
        )
    } else if let Some(stated) = body.mem_mib {
        // The broker raises stated memory to the host's default, clamped to
        // the host's per-job ceiling, which the requester doesn't know. The
        // upper bound still allows the previous 2 GiB per vCPU default.
        let most = stated.max(2048 * u64::from(body.vcpus));
        let least = stated.max(motor_lease::first_party_mem_floor_mib(body.vcpus));
        (
            claims.mem_mib.is_multiple_of(1024) && (least..=most).contains(&claims.mem_mib),
            format!("{least}..={most}"),
        )
    } else {
        (
            motor_lease::first_party_mem_mib_accepted(body.vcpus, claims.mem_mib),
            format!(
                "whole GiB >= {} MiB, or retained {} or {} MiB",
                motor_lease::first_party_mem_floor_mib(body.vcpus),
                motor_lease::job_memory_mib(body.vcpus),
                motor_lease::memory_max_mib(body.vcpus)
            ),
        )
    };
    if claims.vcpus != body.vcpus {
        Some(("vcpus", body.vcpus.to_string(), claims.vcpus.to_string()))
    } else if !memory_ok {
        Some(("mem_mib", expected, claims.mem_mib.to_string()))
    } else if claims.platform != body.platform {
        Some(("platform", body.platform.clone(), claims.platform.clone()))
    } else if claims.net != body.net {
        Some(("net", body.net.to_string(), claims.net.to_string()))
    } else if claims.max_s > body.timeout_s {
        Some((
            "max_s",
            format!("<={}", body.timeout_s),
            claims.max_s.to_string(),
        ))
    } else {
        None
    }
}
/// For how long ck-motor may still wait before it goes on with this lease. The
/// server takes the token, and then Run, only until the token expires.
pub(crate) fn time_to_wait(lease: &Lease) -> Duration {
    lifetime(lease).saturating_sub(RUN_RESERVE)
}
/// For how long the server of this lease still takes Run.
pub(crate) fn time_to_run(lease: &Lease) -> Duration {
    lifetime(lease).saturating_sub(RUN_MARGIN)
}
fn lifetime(lease: &Lease) -> Duration {
    Duration::from_millis(
        lease
            .token_expires_at_ms
            .saturating_sub(crate::storage::now_ms()),
    )
}
/// Whether CLOUD accepts `placement` as a lease's `placement_hint`: a host in
/// the name grammar, optionally with the `boat:` prefix of a Boat placement,
/// and a vm in the name grammar (never null).
pub(crate) fn valid_hint(placement: &Placement) -> bool {
    let host = placement.overflow_machine().unwrap_or(&placement.host);
    motor_lease::valid_name(host) && placement.vm.as_deref().is_some_and(motor_lease::valid_name)
}

pub(crate) fn parse_placement(value: &str) -> Result<Placement, String> {
    let invalid = || format!("expected a broker placement HOST/VM, got {value:?}");
    let (host, vm) = value.split_once('/').ok_or_else(invalid)?;
    let placement = Placement {
        host: host.into(),
        vm: Some(vm.into()),
    };
    if !valid_hint(&placement) {
        return Err(invalid());
    }
    Ok(placement)
}
/// The first member of a lease body that CLOUD's lease parser refuses with
/// 400 `bad_request`, or `None` when it accepts the body. It mirrors the
/// rules of the pinned runners contract (POST /v1/leases and the common wire
/// grammar). Every lease request (spill, repository-routed and direct hosted)
/// is checked here before it is sent.
pub(crate) fn invalid_lease_field(body: &LeaseRequest) -> Option<&'static str> {
    let base64url_43 = |value: &str| {
        value.len() == 43
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    // An unpadded base64url encoding of 32 bytes is 43 characters whose last
    // one carries only 2 data bits, so it is one of these 16.
    let jwk_x = |x: &str| base64url_43(x) && x.ends_with(|c| "AEIMQUYcgkosw048".contains(c));
    let jwk = &body.requester_jwk;
    if !motor_lease::valid_job_id(&body.job_id) {
        Some("job_id")
    } else if !LEASE_VCPUS.contains(&body.vcpus) {
        Some("vcpus")
    } else if !motor_lease::valid_name(&body.platform) {
        Some("platform")
    } else if !base64url_43(&body.workspace_key_hash) {
        Some("workspace_key_hash")
    } else if !base64url_43(&body.repo_hash) {
        Some("repo_hash")
    } else if body.placement_hint.as_ref().is_some_and(|p| !valid_hint(p)) {
        Some("placement_hint")
    } else if body
        .avoid_host
        .as_deref()
        .is_some_and(|host| !motor_lease::valid_name(host))
    {
        Some("avoid_host")
    } else if !LEASE_TIMEOUT_S.contains(&body.timeout_s) {
        Some("timeout_s")
    } else if jwk.kty != "OKP" || jwk.crv != "Ed25519" || !jwk_x(&jwk.x) {
        Some("requester_jwk")
    } else if body.allow_spill.is_none() {
        Some("allow_spill")
    } else if body
        .mem_mib
        .is_some_and(|mib| mib == 0 || mib > 9_007_199_254_740_991 || mib % 1024 != 0)
    {
        Some("mem_mib")
    } else if body.placement.is_some() && body.allow_spill != Some(true) {
        Some("placement")
    } else if body
        .queue_key
        .as_deref()
        .is_some_and(|key| !motor_lease::valid_name(key))
    {
        Some("queue_key")
    } else {
        None
    }
}
/// Logs a lease body by its non-secret members, as a warning: either
/// ck-motor found it invalid and did not send it (`http_status` is `None`,
/// `field` names the member), or the broker refused it with a 4xx status.
/// The requester key and the keyed path hashes are never logged. `route`
/// says why the job wanted a hosted lease (spill, repository_routed,
/// hosted_test or hosted).
fn warn_lease_body(
    id: Uuid,
    body: &LeaseRequest,
    route: &'static str,
    http_status: Option<u16>,
    broker_code: Option<&str>,
    field: Option<&str>,
) {
    let placement_hint = body.placement_hint.as_ref().map_or_else(
        || "none".to_owned(),
        |p| format!("{}/{}", p.host, p.vm.as_deref().unwrap_or("none")),
    );
    let allow_spill = body
        .allow_spill
        .map_or("missing", |b| if b { "true" } else { "false" });
    let avoid_host = body.avoid_host.as_deref().unwrap_or("none");
    match http_status {
        None => tracing::warn!(job_id = %id, route, field = field.unwrap_or("unknown"),
            vcpus = body.vcpus, timeout_s = body.timeout_s, platform = %body.platform,
            net = body.net, allow_spill, placement_hint = %placement_hint, avoid_host,
            "hosted lease body invalid; not sent"),
        Some(http_status) => tracing::warn!(job_id = %id, route, http_status,
            broker_code = broker_code.unwrap_or("none"),
            field = field.unwrap_or("unknown"),
            vcpus = body.vcpus, timeout_s = body.timeout_s, platform = %body.platform,
            net = body.net, allow_spill, placement_hint = %placement_hint, avoid_host,
            "hosted lease body refused by broker"),
    }
}
fn lease_body(
    id: Uuid,
    request: &RunRequest,
    hashes: (String, String),
    hint: Option<Placement>,
    avoid_host: Option<String>,
    requester_jwk: RequesterJwk,
    allow_spill: Option<bool>,
) -> Result<LeaseRequest, Error> {
    Ok(LeaseRequest {
        job_id: id.to_string(),
        vcpus: lease_vcpus(request),
        platform: lease_platform(request.platform.as_ref())?.into(),
        net: request.network.is_some(),
        workspace_key_hash: hashes.0,
        repo_hash: hashes.1,
        // Configured hints can be binding. Refuse an invalid pin during
        // validation rather than silently placing the job somewhere else.
        placement_hint: hint,
        avoid_host,
        timeout_s: request.timeout.ok_or(Error::NoTimeout)?,
        requester_jwk,
        allow_spill,
        mem_mib: match request.platform {
            Some(motor_protocol::Platform::Macos) => Some(MACOS_MEMORY_MIB),
            // Windows machines differ in their VM's memory, so the broker gets
            // the size the job needs, in the whole GiB it takes.
            Some(motor_protocol::Platform::Windows) => Some(
                request
                    .memory_mib
                    .unwrap_or_default()
                    .next_multiple_of(1024)
                    .max(*WINDOWS_MEMORY_MIB.start()),
            ),
            _ => request.memory_mib,
        },
        placement: None,
        queue_key: None,
        client: client_info::sent(),
        wait_s: None,
    })
}
fn reattach_body(key: &SigningKey) -> ReattachRequest {
    ReattachRequest {
        requester_jwk: RequesterJwk::from_key(&key.verifying_key()),
        client: client_info::sent(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpiryDetail {
    Append,
    KeepBoatDetail,
    RecoveryProbe,
}

/// Observations from one queue wait, not lease identity. A replacement fence
/// says nothing about why placement is waiting; keep the last definite answer
/// so its deadline cannot turn a full host into an unreachable host.
#[derive(Default)]
struct WaitAnswers {
    last: Option<Error>,
    last_response: Option<Error>,
    mixed: bool,
    expired: Option<ExpiryDetail>,
    hint: Option<WaitHint>,
    since: Option<tokio::time::Instant>,
}
impl WaitAnswers {
    fn observe(&mut self, error: Error) {
        let answer = match error {
            Error::HostFull | Error::Capacity => Error::NoCapacity(HOST_FULL_RETRY_MS),
            // The old host's withdrawal isn't a new answer to the wait, and the account
            // service says nothing about the broker.
            Error::ReplacePending(_)
            | Error::AccountTransient(_)
            | Error::Vault(crate::hosted_salt::Failure::Locked) => {
                self.last_response = Some(error);
                return;
            }
            answer @ (Error::NoCapacity(_)
            | Error::Connect
            | Error::Broker
            | Error::BrokerTransport
            | Error::ReattachUnknown
            | Error::Provisioning(_)) => answer,
            _ => return,
        };
        self.last_response = Some(error);
        if let Some(last) = self.last {
            self.mixed |= last.code() != answer.code();
        }
        self.last = Some(answer);
    }

    fn expire(&mut self, pending: Error) -> Error {
        self.expired = Some(ExpiryDetail::Append);
        // An overflow sandbox (Boat) that was full keeps its own refusal, whose
        // detail says the job tried overflow capacity, instead of becoming the
        // ordinary refusal for a full registered host.
        if pending == Error::BoatHostFull {
            return pending;
        }
        match self.last {
            Some(Error::NoCapacity(delay)) => {
                Error::NoCapacity(pending.retry_after_ms().unwrap_or(delay))
            }
            Some(answer) if answer.code() == pending.code() => pending,
            Some(answer) => answer,
            None => pending,
        }
    }

    fn reason(&self, error: Error) -> RefusalReason {
        // Callers use queue_wait_exceeded for a wait that ran out, whether
        // it was at the broker or in a machine's own queue.
        if self.expired == Some(ExpiryDetail::RecoveryProbe)
            || (self.expired.is_some()
                && matches!(
                    error,
                    Error::HostFull
                        | Error::BoatHostFull
                        | Error::Capacity
                        | Error::NoCapacity(_)
                        | Error::WorkspaceBusy(_)
                ))
        {
            RefusalReason::QueueWaitExceeded
        } else {
            error.reason()
        }
    }

    fn detail(&self, error: Error, mut detail: String) -> String {
        if matches!(
            self.expired,
            Some(ExpiryDetail::Append | ExpiryDetail::RecoveryProbe)
        ) {
            detail.push_str(&format!(
                "; queue wait expired; final_cause={}",
                error.code()
            ));
            if let Some(last) = self.last_response {
                detail.push_str(&format!("; last_response={}", last.code()));
            }
            if self.mixed {
                detail.push_str("; mixed_answers=true; using last definite answer");
            }
        }
        if self.reason(error) == RefusalReason::QueueWaitExceeded {
            self.hint
                .unwrap_or_default()
                .append(&mut detail, REFUSAL_DETAIL_MAX_BYTES);
        }
        detail
    }
}

enum LeaseDeadline<'a> {
    Fixed(tokio::time::Instant),
    Queue {
        budget: &'a mut QueueBudget,
        storage: &'a Storage,
        job: Uuid,
    },
    RecoveryProbe,
}

enum RebookCause<'a> {
    Restart,
    /// The runner proved that an upload was cut before the command started.
    CutUpload,
    ConnectCapacity(&'a str),
    /// The booked machine could not be reached.
    Unreachable(&'a str),
    RunnerFull(&'a str),
    RunnerDraining(&'a str),
    /// The job's files were packed for longer than the server waits for Run.
    PackedTooLong(&'a str),
    /// The broker gave the booking up before anything was sent to its server.
    GivenUp,
    /// The broker had no server for the job, and another copy of its checkout is
    /// free by now.
    OtherCopy,
}

pub(crate) enum AdmissionRebook {
    Full,
    Draining,
}

/// How often in a row the broker says that a job's copy of its checkout is in
/// use before the job asks for another copy, although no build in this
/// computer's records holds the first. Just after a build ends the broker can be
/// some seconds behind, and then the copy with the latest results is free soon.
const BUSY_ANSWERS: u32 = 3;

/// The job whose copy of its checkout may be chosen again between two bookings.
struct CopyChoice {
    job: Uuid,
    storage: std::sync::Weak<Storage>,
    /// Set when the wait at the broker ended because another copy is free, to
    /// whether the broker had found the job's own copy in use.
    leaves_busy: Option<bool>,
}

impl LeaseDeadline<'_> {
    fn at(&self) -> Option<tokio::time::Instant> {
        match self {
            Self::Fixed(at) => Some(*at),
            Self::Queue { budget, .. } => Some(budget.deadline()),
            Self::RecoveryProbe => None,
        }
    }

    fn clock_runs(&self) -> bool {
        matches!(self, Self::Queue { budget, .. } if budget.runs())
    }

    /// Lets the clock of the job's queue-wait limit run or stand still. `save`
    /// is false only if the caller stores the budget itself.
    fn set_clock(&mut self, runs: bool, save: bool) -> Result<(), Error> {
        let Self::Queue {
            budget,
            storage,
            job,
        } = self
        else {
            return Ok(());
        };
        if budget.runs() == runs {
            return Ok(());
        }
        if runs {
            budget.run();
        } else {
            budget.pause();
        }
        if save {
            save_budget(storage, *job, budget.saved())?;
        }
        Ok(())
    }

    /// Called on every round of a wait. Some minutes after the last save it stores
    /// what the job has spent of its queue-wait limit.
    fn tick(&mut self) -> Result<(), Error> {
        let Self::Queue {
            budget,
            storage,
            job,
        } = self
        else {
            return Ok(());
        };
        budget
            .tick()
            .map_or(Ok(()), |saved| save_budget(storage, *job, saved))
    }
}

fn save_budget(storage: &Storage, job: Uuid, saved: SavedBudget) -> Result<(), Error> {
    storage
        .hosted_update(job, |state| state.queue_budget = Some(saved))
        .map_err(|_| Error::Broker)
}

pub(crate) struct Client {
    /// Takes the place of the shared HTTP client.
    #[cfg(test)]
    http: Option<reqwest::Client>,
    route: HostedJobState,
    account_tokens: Option<Arc<account::AccountTokens>>,
    /// The `error` code of the broker's last refusal, when it was a valid
    /// name. A direct hosted test shows it to the operator.
    broker_code: std::sync::Mutex<Option<String>>,
    /// The HTTP status of the broker's answer to the latest request when it
    /// was not a success, so a lease refusal can be logged with its body.
    broker_status: std::sync::Mutex<Option<u16>>,
    broker_failure: std::sync::Mutex<Option<String>>,
    /// Why the latest finish didn't settle its booking.
    finish_failure: std::sync::Mutex<Option<Error>>,
    /// What the proxy did to the latest connection, if it failed because of it.
    proxy_fault: std::sync::Mutex<Option<String>>,
    wait_answers: std::sync::Mutex<WaitAnswers>,
    /// Set by the broker's first real answer, and from the start for a job that
    /// is placed again.
    in_line: std::sync::atomic::AtomicBool,
    outage: std::sync::Mutex<Option<outage::Outage>>,
    /// How often the broker was asked for the current booking.
    lease_requests: std::sync::atomic::AtomicU32,
    probe_replies: Option<std::sync::Mutex<fence_probe::Replies>>,
    booking_open: Option<Arc<std::sync::Mutex<bool>>>,
    release_recovery: Option<Arc<dyn Fn(Uuid) + Send + Sync>>,
    cancellation: Option<(Uuid, Arc<Storage>, tokio::sync::watch::Receiver<bool>)>,
    draining_retry_after_ms: Option<u64>,
    progress: crate::motor::progress::Reporter,
    captured_paths: Option<crate::snapshot::CapturedPaths>,
    copy_choice: std::sync::Mutex<Option<CopyChoice>>,
    #[cfg(test)]
    connector: Option<Arc<dyn crate::transport::Connector>>,
}
impl Client {
    pub(crate) fn new(route: HostedJobState) -> Self {
        Self {
            #[cfg(test)]
            http: None,
            route,
            account_tokens: None,
            broker_code: std::sync::Mutex::new(None),
            broker_status: std::sync::Mutex::new(None),
            broker_failure: std::sync::Mutex::new(None),
            finish_failure: std::sync::Mutex::new(None),
            proxy_fault: std::sync::Mutex::new(None),
            wait_answers: std::sync::Mutex::new(WaitAnswers::default()),
            in_line: std::sync::atomic::AtomicBool::new(false),
            outage: std::sync::Mutex::new(None),
            lease_requests: std::sync::atomic::AtomicU32::new(0),
            probe_replies: None,
            booking_open: None,
            release_recovery: None,
            cancellation: None,
            draining_retry_after_ms: None,
            progress: crate::motor::progress::Reporter::new(false, 2),
            captured_paths: None,
            copy_choice: std::sync::Mutex::new(None),
            #[cfg(test)]
            connector: None,
        }
    }
    /// The paths to identify the checkout by, instead of resolving them again:
    /// the caller may have removed the checkout since its files were copied.
    /// Captures saved by older versions have none.
    pub(crate) fn with_captured_paths(
        mut self,
        paths: Option<crate::snapshot::CapturedPaths>,
    ) -> Self {
        self.captured_paths = paths;
        self
    }
    pub(crate) fn with_draining_retry_after(mut self, retry_after_ms: Option<u64>) -> Self {
        self.draining_retry_after_ms = retry_after_ms;
        self
    }
    pub(crate) fn with_cancellation(
        mut self,
        id: Uuid,
        storage: Arc<Storage>,
        wake: tokio::sync::watch::Receiver<bool>,
    ) -> Self {
        self.cancellation = Some((id, storage, wake));
        self
    }

    /// The job this client places, when it was built for one job.
    fn job_id(&self) -> Option<Uuid> {
        self.cancellation.as_ref().map(|(id, _, _)| *id)
    }

    fn cancel_pending(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(|(id, storage, _)| storage.pending_cancel(*id))
    }

    async fn cancelled(&self) {
        let Some((_, _, wake)) = &self.cancellation else {
            return std::future::pending().await;
        };
        let mut wake = wake.clone();
        loop {
            wake.borrow_and_update();
            if self.cancel_pending() {
                return;
            }
            if wake.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    async fn while_placing<T>(
        &self,
        future: impl std::future::Future<Output = T>,
    ) -> Result<T, Error> {
        tokio::select! {
            biased;
            _ = self.cancelled() => Err(Error::Cancelled),
            result = future => Ok(result),
        }
    }

    /// The `error` code of the broker's last refusal seen by this client.
    pub(crate) fn broker_code(&self) -> Option<String> {
        self.broker_code.lock().unwrap().clone()
    }
    pub(crate) fn refusal_reason(&self, error: Error) -> RefusalReason {
        self.wait_answers.lock().unwrap().reason(error)
    }
    pub(crate) fn refusal_detail(&self, error: Error, mut detail: String) -> String {
        let not_enabled = || {
            let tokens = self.account_tokens.as_ref();
            tokens.is_some_and(|tokens| tokens.not_enabled())
        };
        if error == Error::Budget && not_enabled() {
            detail = format!("{}: {}", error.code(), account::NOT_ENABLED);
        }
        let mut detail = self.wait_answers.lock().unwrap().detail(error, detail);
        if let (Error::Connect | Error::BrokerTransport | Error::Spki, Some(fault)) =
            (error, self.proxy_fault.lock().unwrap().as_deref())
        {
            detail.push_str(&format!(": {fault}"));
        }
        if !self.route.run_sent()
            && matches!(error, Error::HostFull | Error::Capacity)
            && self.broker_code().as_deref() == Some("job_finished")
        {
            detail.push_str(": server refused admission while restarting or full");
        }
        self.append_outage(error, &mut detail);
        detail
    }
    fn finish_failure(&self) -> Error {
        self.finish_failure.lock().unwrap().unwrap_or(Error::Broker)
    }
    pub(crate) fn wait_expired(&self, pending: Error) -> Error {
        self.wait_answers.lock().unwrap().expire(pending)
    }
    pub(crate) fn queue_wait_expiry_detail(&self, pending: Option<Error>) -> Option<String> {
        let mut answers = self.wait_answers.lock().unwrap();
        let pending = pending.or(answers.last_response).or_else(|| {
            // A rebooking after an admission refusal survives a restart even
            // when the previous process's replies are gone.
            self.route.runner_full_rebook.then_some(Error::HostFull)
        })?;
        let error = if answers.expired.is_some() {
            pending
        } else {
            answers.expire(pending)
        };
        let mut detail = answers.detail(error, error.detail());
        self.append_outage(error, &mut detail);
        Some(detail)
    }
    fn boat_wait_expired(&self) -> Error {
        // Boat's settlement and rebooking waits already have their own detail.
        self.wait_answers.lock().unwrap().expired = Some(ExpiryDetail::KeepBoatDetail);
        Error::BoatHostFull
    }
    /// The broker's 4xx status for the latest request, if it answered one.
    fn broker_client_error(&self) -> Option<u16> {
        self.broker_status
            .lock()
            .unwrap()
            .filter(|status| (400..500).contains(status))
    }
    pub(crate) fn with_account_tokens(
        mut self,
        tokens: Option<Arc<account::AccountTokens>>,
    ) -> Self {
        self.account_tokens = tokens;
        self
    }
    pub(crate) fn with_booking_gate(mut self, gate: Arc<std::sync::Mutex<bool>>) -> Self {
        self.booking_open = Some(gate);
        self
    }
    pub(crate) fn with_release_recovery(
        mut self,
        recovery: Arc<dyn Fn(Uuid) + Send + Sync>,
    ) -> Self {
        self.release_recovery = Some(recovery);
        self
    }
    pub(crate) fn with_progress(mut self, progress: crate::motor::progress::Reporter) -> Self {
        self.progress = progress;
        self
    }
    #[cfg(test)]
    pub(crate) fn with_connector(
        mut self,
        connector: Option<Arc<dyn crate::transport::Connector>>,
    ) -> Self {
        self.connector = connector;
        self
    }
    async fn post<T: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &T,
    ) -> Result<R, Error> {
        *self.broker_failure.lock().unwrap() = Some("bearer acquisition pending".into());
        let bearer = self.bearer().await.inspect_err(|error| {
            *self.broker_failure.lock().unwrap() =
                Some(format!("bearer acquisition failed: {}", error.code()));
        })?;
        self.post_authorized(path, body, bearer).await
    }
    async fn bearer(&self) -> Result<String, Error> {
        self.bearer_answer(true).await
    }
    /// `ready` waits out the vault's refusals just after ck-motor's start.
    /// Placement passes false, because its own retry waits them out and can be
    /// cancelled.
    async fn bearer_answer(&self, ready: bool) -> Result<String, Error> {
        match self.route.token_source {
            BrokerTokenSource::Fake => {
                std::env::var("MOTOR_FAKE_BROKER_TOKEN").map_err(|_| Error::Auth)
            }
            BrokerTokenSource::CkAccount => {
                let tokens = self.account_tokens.as_ref().ok_or(Error::AccountNotFound)?;
                if ready {
                    tokens.fetch_ready(false).await.1
                } else {
                    tokens.bearer().await
                }
            }
        }
    }
    async fn placement_bearer(
        &self,
        deadline: tokio::time::Instant,
        on_timeout: impl FnOnce() -> Error,
    ) -> Result<String, Error> {
        let mut retry_deadline = deadline;
        let mut last_transient = None;
        let mut backoff = crate::vault::startup::Backoff::default();
        loop {
            let (error, hint) = match self
                .while_placing(tokio::time::timeout_at(
                    retry_deadline,
                    self.bearer_answer(false),
                ))
                .await?
            {
                Ok(Err(error)) if error.no_token_yet() => (error, error.retry_after_ms()),
                Ok(result) => return result,
                Err(_) => return Err(last_transient.unwrap_or_else(on_timeout)),
            };
            let now = tokio::time::Instant::now();
            // Start the retry window at the first transient answer and retain
            // the account cause if a later fetch runs out of time.
            if last_transient.is_none() {
                retry_deadline = deadline.min(now + BROKER_TRANSPORT_BUDGET);
            }
            last_transient = Some(error);
            let retry_at = backoff.next(hint, retry_deadline);
            self.progress
                .phase(motor_protocol::ProgressPhase::PlacementWait);
            #[cfg(test)]
            tracing::info!("hosted account retry wait");
            self.while_placing(tokio::time::sleep_until(retry_at))
                .await?;
            if tokio::time::Instant::now() >= retry_deadline {
                return Err(error);
            }
        }
    }
    async fn http(&self) -> (reqwest::Client, Option<cortexkit_tls::proxy::Proxy>) {
        #[cfg(test)]
        if let Some(http) = &self.http {
            return (http.clone(), None);
        }
        shared_http::client(&self.route.broker_url).await
    }
    async fn post_once<T: Serialize>(
        &self,
        path: &str,
        body: &T,
        bearer: &str,
        held: bool,
    ) -> Result<reqwest::Response, Error> {
        *self.broker_failure.lock().unwrap() = Some("broker HTTP request pending".into());
        *self.broker_status.lock().unwrap() = None;
        let url = format!("{}{path}", self.route.broker_url.trim_end_matches('/'));
        *self.proxy_fault.lock().unwrap() = None;
        let (http, proxy) = self.http().await;
        let mut request = http.post(&url).bearer_auth(bearer).json(body);
        if held {
            if self.cancel_pending() {
                return Err(Error::Cancelled);
            }
            request = request.timeout(lease_wait::REQUEST_LIMIT);
        }
        let reply = request.send().await.map_err(|error| {
            *self.broker_failure.lock().unwrap() = Some(format!("transport: {error}"));
            *self.proxy_fault.lock().unwrap() = proxy::request_fault(proxy.as_ref(), &url, &error);
            tracing::info!(
                path,
                connect = error.is_connect(),
                timeout = error.is_timeout(),
                "hosted broker request failed"
            );
            broker_reply_error(error)
        })?;
        tracing::info!(
            path,
            http_status = reply.status().as_u16(),
            wait_s = held.then_some(lease_wait::SECONDS),
            job_id = self.job_id().map(tracing::field::display),
            "hosted broker replied"
        );
        self.observe_probe_reply(path, reply.status().as_u16());
        Ok(reply)
    }
    async fn post_with_refresh<T: Serialize>(
        &self,
        path: &str,
        body: &T,
        mut bearer: String,
        held: bool,
    ) -> Result<reqwest::Response, Error> {
        let mut reply = self.post_once(path, body, &bearer, held).await?;
        if self.route.token_source == BrokerTokenSource::CkAccount
            && reply.status() == reqwest::StatusCode::UNAUTHORIZED
        {
            let tokens = self.account_tokens.as_ref().ok_or(Error::AccountNotFound)?;
            tokens.invalidate(&bearer).await;
            self.discard_probe_reply(path, reply).await;
            bearer = tokens.bearer().await?;
            reply = self.post_once(path, body, &bearer, held).await?;
            if reply.status() == reqwest::StatusCode::UNAUTHORIZED {
                self.discard_probe_reply(path, reply).await;
                tokens.invalidate(&bearer).await;
                *self.broker_status.lock().unwrap() = Some(401);
                *self.broker_failure.lock().unwrap() =
                    Some("HTTP 401, account bearer rejected".into());
                return Err(Error::AccountInvalid);
            }
        }
        client_info::refused_as_too_old(reply).await
    }
    async fn post_authorized<T: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &T,
        bearer: String,
    ) -> Result<R, Error> {
        self.post_attempt(path, body, bearer, false, &mut false)
            .await
    }
    async fn post_attempt<T: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &T,
        bearer: String,
        held: bool,
        plain_capacity: &mut bool,
    ) -> Result<R, Error> {
        let reply = self.post_with_refresh(path, body, bearer, held).await?;
        if reply.status().as_u16() == 202 && path == "/v1/leases" {
            self.report_overflow_limits(OverflowLimits::default());
            self.report_project_order(ProjectOrder::default());
            self.report_account_limit(None);
            self.report_queue(None);
            let provisioning: ProvisioningReply = client_info::understood(path, reply).await?;
            return if provisioning.status == "provisioning" {
                Err(Error::Provisioning(provisioning.retry_after_ms))
            } else {
                Err(Error::Broker)
            };
        }
        if !reply.status().is_success() {
            let status = reply.status().as_u16();
            let retry_after_ms = reply
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .map(|seconds| seconds.saturating_mul(1000))
                .unwrap_or(MIN_PROVISIONING_RETRY_MS);
            let code = match reply.json::<serde_json::Value>().await {
                Ok(code) => Some(code),
                Err(error) if broker_reply_lost(&error) => {
                    *self.broker_failure.lock().unwrap() =
                        Some(format!("HTTP {status}, lost reply: {error}"));
                    return Err(Error::BrokerTransport);
                }
                Err(_) => None,
            };
            self.observe_probe_error(path, code.as_ref());
            let broker_code = code
                .as_ref()
                .and_then(|v| v.get("error"))
                .and_then(|v| v.as_str())
                .filter(|code| motor_lease::valid_name(code));
            // The broker's optional `reason` (for example `workspace_busy`)
            // tells a wait behind the job's own checkout from plain capacity.
            let broker_reason = code
                .as_ref()
                .and_then(|v| v.get("reason"))
                .and_then(|v| v.as_str())
                .filter(|reason| motor_lease::valid_name(reason));
            let transport_error = broker_transport_reply(path, status, broker_code);
            tracing::info!(
                path,
                job_id = self.job_id().map(tracing::field::display),
                http_status = status,
                broker_code,
                broker_reason,
                transport_error,
                "hosted broker refused"
            );
            *self.broker_code.lock().unwrap() = broker_code.map(str::to_owned);
            *self.broker_status.lock().unwrap() = Some(status);
            *self.broker_failure.lock().unwrap() =
                Some(format!("HTTP {status}, broker_code={broker_code:?}"));
            if transport_error {
                return Err(Error::BrokerTransport);
            }
            let no_capacity = code.as_ref().filter(|_| {
                status == 503 && path == "/v1/leases" && broker_code == Some("no_capacity")
            });
            if let Some(reply) = no_capacity {
                *plain_capacity = reply.get("reason").is_none();
                self.report_overflow_limits(OverflowLimits::from_refusal(reply));
            }
            self.report_account_limit(no_capacity.and_then(AccountLimit::from_refusal));
            // Unlike the job's own limits, the order and the queue can change
            // with every answer, so any other refusal withdraws them.
            self.report_project_order(
                no_capacity
                    .map(ProjectOrder::from_refusal)
                    .unwrap_or_default(),
            );
            self.report_queue(no_capacity.and_then(BrokerQueue::from_refusal));
            // Account policy refusals apply only to lease creation; other
            // routes must keep treating a 403 as an authentication failure.
            if status == 403 && path == "/v1/leases" && broker_code == Some("boat_only_not_allowed")
            {
                return Err(Error::BoatOnlyNotAllowed);
            }
            if status == 403
                && path == "/v1/leases"
                && code
                    .as_ref()
                    .and_then(|v| v.get("error"))
                    .and_then(|v| v.as_str())
                    == Some("account_closed")
            {
                return Err(Error::AccountClosed);
            }
            let limit = |field| {
                code.as_ref()
                    .and_then(|v| v.get(field))
                    .and_then(serde_json::Value::as_u64)
            };
            if path == "/v1/leases" && broker_code == Some("platform_unsupported") {
                return Err(Error::Platform {
                    reason: broker_reason.and_then(RequestField::new),
                    max_vcpus: limit("max_vcpus"),
                    max_mem_mib: limit("max_mem_mib"),
                });
            }
            if matches!(status, 401 | 403) {
                return Err(Error::Auth);
            }
            return Err(
                match code
                    .as_ref()
                    .and_then(|v| v.get("error"))
                    .and_then(|v| v.as_str())
                {
                    Some("job_admitted") => Error::Admitted,
                    Some("job_finished") if status == 409 => Error::Finished,
                    Some("replace_pending")
                        if status == 503
                            && (path == "/v1/leases" || path.ends_with("/replace")) =>
                    {
                        Error::ReplacePending(retry_after_ms)
                    }
                    Some("no_capacity")
                        if status == 503
                            && path == "/v1/leases"
                            && code.as_ref().and_then(|v| v["reason"].as_str())
                                == Some("workspace_busy") =>
                    {
                        Error::WorkspaceBusy(bounded_provisioning_retry_ms(retry_after_ms))
                    }
                    Some("capacity" | "no_capacity")
                        if status == 503
                            && (path.ends_with("/replace")
                                || (path == "/v1/leases"
                                    && broker_code == Some("no_capacity")
                                    && self.route.capacity_routed())) =>
                    {
                        Error::NoCapacity(bounded_provisioning_retry_ms(retry_after_ms))
                    }
                    Some("capacity" | "no_capacity") => Error::Capacity,
                    // Keyed on the error code alone: the broker sends it with
                    // HTTP 422, but no status makes it worth retrying. The
                    // limits are informational; missing or malformed
                    // values are recorded independently as unknown.
                    Some("no_host_fits") if path == "/v1/leases" => Error::NoHostFits(
                        limit("max_vcpus"),
                        limit("max_mem_mib"),
                        broker_reason.and_then(RequestField::new),
                    ),
                    Some("host_full") => Error::HostFull,
                    Some("job_unknown") if status == 404 && path.ends_with("/replace") => {
                        Error::NotGranted
                    }
                    Some("job_released") => Error::Released,
                    // A refused lease has no granted lease for release to cancel.
                    Some("job_unknown") if status == 404 && path.ends_with("/release") => {
                        Error::NotGranted
                    }
                    Some("job_unknown") if status == 404 && path.ends_with("/reattach") => {
                        Error::ReattachUnknown
                    }
                    Some("budget_exhausted") => Error::Budget,
                    Some("no_credit") if status == 402 => Error::NoCredit,
                    Some("platform_unsupported") => Error::Platform {
                        reason: None,
                        max_vcpus: None,
                        max_mem_mib: None,
                    },
                    Some("sandbox_lost") if status == 409 => Error::SandboxLost,
                    // The broker could not parse the lease body. Nothing was
                    // booked, so a spilled job can go back to the build
                    // server. Old brokers may omit the offending member.
                    Some("bad_request") if status == 400 && path == "/v1/leases" => {
                        Error::RequestInvalid(
                            code.as_ref()
                                .and_then(|v| v.get("field"))
                                .and_then(serde_json::Value::as_str)
                                .and_then(RequestField::new),
                        )
                    }
                    Some("job_conflict" | "bad_request") => Error::Rejected,
                    other if status == 409 => {
                        let broker_code = other
                            .filter(|code| motor_lease::valid_name(code))
                            .unwrap_or("invalid_error_code");
                        tracing::warn!(broker_code, "unrecognized hosted broker conflict");
                        Error::BrokerRefused
                    }
                    // A newer broker may name another reason why the account
                    // can't pay. Asking again gets the same answer, and the
                    // broker isn't unreachable.
                    _ if status == 402 => Error::BrokerRefused,
                    _ => Error::Broker,
                },
            );
        }
        if path == "/v1/leases" {
            self.report_overflow_limits(OverflowLimits::default());
            self.report_project_order(ProjectOrder::default());
            self.report_account_limit(None);
            self.report_queue(None);
        }
        client_info::understood(path, reply)
            .await
            .inspect_err(|error| {
                *self.broker_failure.lock().unwrap() =
                    Some(format!("invalid broker response: {}", error.code()));
            })
    }
    /// Changes the hint of a job for a Linux server, or of one for a macOS or
    /// Windows server.
    fn update_hint(&self, fixed_vm: bool, update: impl FnOnce(&mut WaitHint)) {
        let mut answers = self.wait_answers.lock().unwrap();
        if let Some(hint) = answers.hint.as_mut().filter(|h| h.fixed_vm == fixed_vm) {
            update(hint);
        }
    }
    fn report_overflow_limits(&self, overflow: OverflowLimits) {
        self.update_hint(false, |hint| hint.overflow = overflow);
    }
    fn report_project_order(&self, order: ProjectOrder) {
        for fixed_vm in [false, true] {
            self.update_hint(fixed_vm, |hint| hint.order = order);
        }
    }
    fn report_account_limit(&self, limit: Option<AccountLimit>) {
        for fixed_vm in [false, true] {
            self.update_hint(fixed_vm, |hint| hint.account_limit = limit);
        }
    }
    fn report_queue(&self, queue: Option<BrokerQueue>) {
        self.update_hint(true, |hint| hint.queue = queue);
    }
    fn queue_known(&self) -> bool {
        let hint = self.wait_answers.lock().unwrap().hint;
        hint.is_some_and(|hint| hint.queue.is_some())
    }
    /// The job to name in the advice to run `ck motor first`, once it has
    /// waited long enough and the broker's latest answer says the command
    /// would help.
    fn first_offer(&self) -> Option<Uuid> {
        let answers = self.wait_answers.lock().unwrap();
        let waited = answers.since?.elapsed();
        (answers.hint?.order.can_go_first && waited >= wait_hint::FIRST_OFFER_AFTER)
            .then(|| self.job_id())
            .flatten()
    }
    pub(crate) async fn release(&self, id: Uuid) -> Result<(), Error> {
        if self
            .route
            .placement
            .as_ref()
            .is_some_and(|p| p.is_overflow())
        {
            return Err(Error::Admitted);
        }
        let id = self.route.runner_id(id);
        self.release_booking(id).await
    }
    pub(crate) async fn release_booking(&self, id: Uuid) -> Result<(), Error> {
        self.post::<_, motor_lease::ReleaseReply>(
            &format!("/v1/leases/{id}/release"),
            &ReleaseRequest::default(),
        )
        .await
        .map(|_| ())
    }
    pub(crate) async fn attach(&self, id: Uuid, storage: &Storage) -> Result<Channel, Error> {
        let key = requester()?;
        let runner_id = self.route.runner_id(id);
        let lease: Lease = self
            .post_ready(
                &format!("/v1/leases/{runner_id}/reattach"),
                &reattach_body(&key),
            )
            .await?;
        if self
            .route
            .placement
            .as_ref()
            .is_some_and(|p| p != &lease.placement)
            || (lease.ssh.is_none()
                && (self
                    .route
                    .endpoint
                    .as_ref()
                    .is_some_and(|e| e != &lease.endpoint)
                    || self
                        .route
                        .endpoint_spki_sha256
                        .as_ref()
                        .is_some_and(|p| p != &lease.endpoint_spki_sha256)))
        {
            return Err(Error::Auth);
        }
        storage
            .hosted_update(id, |state| state.lease(&lease))
            .map_err(|_| Error::Broker)?;
        self.connect(id, runner_id, &lease, &key, motor_lease::Purpose::Attach)
            .await
            .map_err(|failure| {
                tracing::info!(job_id = %id, code = failure.error.code(), step = failure.step,
                    cause = failure.host_reason.as_deref().unwrap_or(failure.error.code()),
                    host_reason = failure.host_reason.as_deref().unwrap_or(""), "hosted attach failed");
                if failure.host_reason.as_deref() == Some("auth") {
                    Error::AttachAuth
                } else {
                    failure.error
                }
            })
    }
    #[cfg(test)]
    pub(crate) async fn run(
        &self,
        id: Uuid,
        request: &RunRequest,
        storage: &Arc<Storage>,
    ) -> Result<(Channel, Lease), Error> {
        self.run_for_caller(id, request, storage, "direct", &mut None, false)
            .await
    }
    pub(crate) async fn run_for_caller(
        &self,
        id: Uuid,
        request: &RunRequest,
        storage: &Arc<Storage>,
        caller: &str,
        budget: &mut Option<QueueBudget>,
        mut recovery_probe: bool,
    ) -> Result<(Channel, Lease), Error> {
        let fixed_vm = fixed_vm(request.platform.as_ref());
        *self.wait_answers.lock().unwrap() = WaitAnswers {
            hint: Some(WaitHint {
                fixed_vm,
                network: !fixed_vm && request.network.is_some(),
                command_line: caller == "direct",
                ..WaitHint::default()
            }),
            since: Some(tokio::time::Instant::now()),
            ..WaitAnswers::default()
        };
        self.progress
            .phase(motor_protocol::ProgressPhase::PlacementWait);
        let job = storage.job(id).ok_or(Error::Broker)?;
        let placement_started = tokio::time::Instant::now();
        // Only the first request of a new submission gives up soon: a person who
        // starts a build wants to know at once that nobody answers.
        self.in_line
            .store(budget.is_some(), std::sync::atomic::Ordering::Relaxed);
        let budget = budget.get_or_insert_with(|| QueueBudget::new(job.queue_wait_limit_s, 0));
        budget.run();
        // After a capacity refusal, a request cut off by the deadline still
        // ends a wait for a free slot, not a wait for a reachable broker.
        let mut cut_off = Error::Provisioning(MIN_PROVISIONING_RETRY_MS);
        if self.route.runner_full_rebook {
            cut_off = Error::HostFull;
            self.wait_answers.lock().unwrap().observe(cut_off);
            self.wait_rebook_after(budget.deadline(), cut_off, self.draining_retry_after_ms)
                .await?;
        }
        // Just after a start this waits until the vault recognises ck-motor.
        let salt_deadline = if recovery_probe {
            tokio::time::Instant::now() + BROKER_TRANSPORT_BUDGET
        } else {
            budget.deadline()
        };
        let salt = self
            .while_placing(tokio::time::timeout_at(
                salt_deadline,
                storage.hosted_salt.get(),
            ))
            .await?
            .map_err(|_| self.wait_expired(cut_off))?
            .map_err(Error::Vault)?;
        let avoid_host = job
            .hosted
            .as_ref()
            .and_then(|state| state.avoid_host.clone());
        if fixed_vm && self.route.boat_only {
            return Err(Error::Rejected);
        }
        let allow_spill = !fixed_vm
            && request.network.is_none()
            && !job
                .hosted
                .as_ref()
                .is_some_and(|state| state.repository_routed || state.fleet_no_spill);
        // Overflow machines are reached only through ssh. Without it, or behind a
        // proxy, the job must ask for one of the servers, which it reaches over TLS.
        let allow_spill =
            allow_spill && (self.route.boat_only || Box::pin(ssh_reaches_overflow()).await);
        let route = job.hosted.as_ref().map_or("hosted", |state| {
            if state.repository_routed {
                "repository_routed"
            } else if state.fleet_routed {
                "fleet_routed"
            } else if state.hosted_test {
                "hosted_test"
            } else {
                "hosted"
            }
        });
        let repository_hint = job
            .hosted
            .as_ref()
            .and_then(|state| state.repository_placement_hint.clone());
        let paths = self.captured_paths.clone().or_else(|| {
            crate::snapshot::CapturedPaths::resolve(
                &request.workspace_key,
                &request.repository_root,
            )
        });
        let slot = job.hosted.as_ref().and_then(|state| state.workspace_slot);
        let stored_request = job.hosted.and_then(|state| {
            state.lease_request.map(|mut body| {
                body.queue_key = state.lease_queue_key;
                body.wait_s = None;
                body
            })
        });
        let (mut body, first, hashes) = match stored_request {
            // The broker hashes fields including allow_spill and placement_hint.
            // Replay them unchanged even if the current policy would differ.
            Some(body) => {
                // Without the checkout's path the job keeps its copy.
                let hashes = paths
                    .and_then(|paths| {
                        let path = broker_path(&paths.workspace, CALLER).ok()?;
                        Some(crate::storage::checkout_copies::workspace_hashes(
                            &salt, &path,
                        ))
                    })
                    .filter(|hashes| {
                        crate::storage::checkout_copies::can_choose_again(&body, slot, hashes)
                    });
                (body, false, hashes)
            }
            None => {
                // Only configured hints may opt into an explicit-only host.
                // Workspace affinity belongs to the broker's current warm inventory,
                // matched by workspace_key_hash, not a previous job's placement.
                let paths = paths.ok_or(Error::Path)?;
                let hashes = crate::storage::checkout_copies::workspace_hashes(
                    &salt,
                    &broker_path(&paths.workspace, CALLER)?,
                );
                let mut body = lease_body(
                    id,
                    request,
                    (
                        hashes[0].clone(),
                        keyed_hash(
                            &salt,
                            "ck-repo-v1",
                            &broker_path(&paths.repository_root, CALLER)?,
                        ),
                    ),
                    repository_hint,
                    avoid_host,
                    RequesterJwk::from_key(&requester()?.verifying_key()),
                    Some(allow_spill),
                )?;
                // The caller's UUID is 36 ASCII hex digits and hyphens. Unlike
                // the lease job ID, it does not change on a capacity re-book.
                body.queue_key = Some(id.to_string());
                (body, true, Some(hashes))
            }
        };
        // Older clients cannot decode placement in a stored lease body. Restore
        // it from the route before every send, including after a restart.
        if self.route.boat_only {
            body.placement = Some(motor_lease::LeasePlacement::Boat);
        }
        // Never send a body the broker would refuse. The requester key that
        // each attempt below puts in is freshly generated and always valid.
        if let Some(field) = invalid_lease_field(&body) {
            warn_lease_body(id, &body, route, None, None, Some(field));
            return Err(Error::RequestInvalid(RequestField::new(field)));
        }
        let mut boat_host_full = false;
        // Keep retries and fresh bookings bound to this submission's requester.
        // Restart recovery rotates the booking ID before entering this loop.
        let key = requester()?;
        body.requester_jwk = RequesterJwk::from_key(&key.verifying_key());
        if let Some(hashes) = hashes.as_ref().filter(|_| first) {
            storage.assign_checkout_copy(id, &request.workspace_key, hashes, &mut body)
        } else {
            storage.hosted_update(id, |state| {
                state.lease_queue_key.clone_from(&body.queue_key);
                state.lease_request = Some(body.clone());
            })
        }
        .map_err(|_| Error::Broker)?;
        // An overflow machine uses none of the servers' copies.
        let hashes = hashes.filter(|_| !fixed_vm && !self.route.boat_only);
        *self.copy_choice.lock().unwrap() = hashes.is_some().then(|| CopyChoice {
            job: id,
            storage: Arc::downgrade(storage),
            leaves_busy: None,
        });
        let mut copy_busy = false;
        'lease_requests: loop {
            if self.cancel_pending() {
                return Err(Error::Cancelled);
            }
            // A request that gave up while the checkout was busy left it paused.
            budget.run();
            if let Some(saved) = budget.tick() {
                save_budget(storage, id, saved)?;
            }
            self.progress
                .phase(motor_protocol::ProgressPhase::PlacementWait);
            // Changes nothing once this booking was asked for.
            if let Some(hashes) = &hashes {
                storage
                    .choose_checkout_copy_again(id, hashes, copy_busy, &mut body)
                    .map_err(|_| Error::Broker)?;
            }
            copy_busy = false;
            let state = storage
                .job(id)
                .and_then(|j| j.hosted)
                .ok_or(Error::Broker)?;
            let preflight_deadline = if recovery_probe {
                tokio::time::Instant::now() + BROKER_TRANSPORT_BUDGET
            } else {
                budget.deadline()
            };
            if state.placement_attempts >= 3 {
                return Err(Error::Connect);
            }
            if let Some(iat) = state.retry_iat {
                if self
                    .while_placing(tokio::time::timeout_at(
                        preflight_deadline,
                        wait_after_iat(iat),
                    ))
                    .await?
                    .is_err()
                {
                    return Err(self.wait_expired(cut_off));
                }
            }
            let attempt = state.placement_attempts;
            let hosted_test = state.hosted_test;
            let capacity_routed = state.capacity_routed();
            let runner_id = state.runner_id(id);
            // Acquire credentials before recording this attempt: a vault refusal
            // means no HTTP request was sent to create a reservation for it.
            let bearer = if self.is_in_line() && !recovery_probe {
                let mut limit = LeaseDeadline::Queue {
                    budget: &mut *budget,
                    storage,
                    job: id,
                };
                Box::pin(self.bearer_in_line(&mut limit, cut_off)).await?
            } else {
                self.placement_bearer(preflight_deadline, || self.wait_expired(cut_off))
                    .await?
            };
            // Even if the lease response is lost, the broker may have issued a
            // token. Wait past its possible issue second before requesting another:
            // the host accepts a replacement run token only with a greater iat.
            {
                let gate = self.booking_open.as_ref().map(|gate| gate.lock().unwrap());
                if gate.as_ref().is_some_and(|open| !**open) {
                    return Err(Error::Shutdown);
                }
                storage
                    .hosted_update(id, |state| {
                        state.lease_attempted = true;
                        state.placement_attempts += 1;
                        state.retry_iat = Some(now_s());
                        state.queue_budget = Some(budget.saved());
                    })
                    .map_err(|_| Error::Broker)?;
            }
            tracing::info!(job_id = %id, attempt, vcpus = body.vcpus, platform = %body.platform,
                caller, repo = %Path::new(&request.repository_root).file_name().unwrap_or_default().to_string_lossy(),
                // A prefix of the salted hash the broker already receives: enough to
                // follow one workspace across hosts in the log, and reveals no path.
                workspace = %body.workspace_key_hash.get(..8).unwrap_or_default(),
                queue_key = if body.queue_key.is_some() { "yes" } else { "no" },
                "hosted lease requested");
            let request_cut_off =
                std::mem::replace(&mut cut_off, Error::Provisioning(MIN_PROVISIONING_RETRY_MS));
            let reply = self
                .post_ready_authorized(
                    "/v1/leases",
                    &body,
                    bearer,
                    if recovery_probe {
                        LeaseDeadline::RecoveryProbe
                    } else {
                        LeaseDeadline::Queue {
                            budget: &mut *budget,
                            storage,
                            job: id,
                        }
                    },
                    request_cut_off,
                )
                .await;
            let lease: Lease = match reply {
                Ok(next) => next,
                Err(error) => {
                    tracing::info!(job_id = %id, attempt, code = error.code(), "hosted lease not granted");
                    if let Some(status) = self.broker_client_error() {
                        warn_lease_body(
                            id,
                            &body,
                            route,
                            Some(status),
                            self.broker_code().as_deref(),
                            error.request_field(),
                        );
                    }
                    if let Some(busy) = self.leaves_copy() {
                        // The broker booked nothing, so the job can ask for the
                        // other copy, with a new booking under its old queue key.
                        // The old one isn't released, because it never held a server.
                        self.rebook(
                            id,
                            &mut body,
                            storage,
                            true,
                            Some(budget.saved()),
                            RebookCause::OtherCopy,
                        )?;
                        cut_off = if boat_host_full {
                            Error::BoatHostFull
                        } else {
                            error
                        };
                        copy_busy = busy;
                        continue 'lease_requests;
                    }
                    match error {
                        error if recovery_probe => {
                            let mut answers = self.wait_answers.lock().unwrap();
                            // The probe spends no queue budget. A capacity refusal
                            // or an expired provisioning claim confirms placement
                            // could not use the already exhausted budget.
                            if matches!(
                                error,
                                Error::NoCapacity(_) | Error::Capacity | Error::HostFull
                            ) || (matches!(error, Error::Provisioning(_))
                                && answers.expired.is_some())
                            {
                                answers.expired = Some(ExpiryDetail::RecoveryProbe);
                            }
                            return Err(error);
                        }
                        Error::NoCapacity(_) | Error::Provisioning(_) if boat_host_full => {
                            return Err(Error::BoatHostFull);
                        }
                        // No host can fit this job's shape, so the same
                        // request would be refused again. The caller decides
                        // where the job goes instead.
                        Error::NoHostFits(..) => return Err(error),
                        // The account is closed for good; asking again is
                        // refused the same way.
                        Error::AccountClosed => return Err(error),
                        // A direct hosted test reports the broker's answer at
                        // once rather than waiting for capacity to appear.
                        Error::Capacity | Error::HostFull if hosted_test => return Err(error),
                        // The broker had booked a server and its reply was lost.
                        // The server heard nothing of the job, so the broker gave
                        // the booking up. The job never started and waits on with
                        // a new booking. A booking that was asked for only once
                        // can't have been given up.
                        Error::Finished | Error::Released
                            if !state.run_sent()
                                && self
                                    .lease_requests
                                    .load(std::sync::atomic::Ordering::Relaxed)
                                    > 1 =>
                        {
                            self.rebook(
                                id,
                                &mut body,
                                storage,
                                true,
                                Some(budget.saved()),
                                RebookCause::GivenUp,
                            )?;
                            continue 'lease_requests;
                        }
                        Error::Broker | Error::ReattachUnknown if attempt < 2 => continue,
                        error if error.replaceable() && attempt < 2 => continue,
                        error => return Err(error),
                    }
                }
            };
            recovery_probe = false;
            let boat = lease.is_overflow();
            // Record the placement before judging the lease. A booked Boat job
            // can only be settled with finish (release answers job_admitted), so
            // whatever is decided next must know where the broker placed it.
            budget.pause();
            storage
                .hosted_update(id, |state| {
                    state.lease(&lease);
                    state.queue_budget = Some(budget.saved());
                })
                .map_err(|_| Error::Broker)?;
            if boat && fixed_vm {
                // Keep the grant for settlement, but never connect to Boat for a fixed-size VM job.
                return Err(Error::Rejected);
            }
            if self.cancel_pending() {
                return Err(Error::Cancelled);
            }
            tracing::info!(job_id = %id, attempt, provider = if boat { "boat" } else { "first_party" },
                host = %lease.placement.host, vm = lease.placement.vm.as_deref().unwrap_or(""),
                max_s = lease.max_s, "hosted lease granted");
            let claims = tls::claims(runner_id, &lease, &key, motor_lease::Purpose::Run)?;
            if let Some((field, expected, actual)) = resource_mismatch(&claims, &body, boat) {
                tracing::info!(job_id = %id, field, expected = %expected, actual = %actual,
                    "hosted lease claims mismatch");
                return Err(Error::ClientTooOld);
            }
            storage.history_lease(id, &lease.placement, claims.mem_mib);
            storage
                .hosted_update(id, |state| state.retry_iat = Some(claims.iat))
                .map_err(|_| Error::Broker)?;
            if lease.max_s < 10 {
                return Err(Error::Short);
            }
            tracing::info!(job_id = %id, attempt, transport = if lease.ssh.is_some() { "ssh" } else { "tls" },
                "hosted connect started");
            self.progress.hosted_connect(state.workspace_slot);
            let start_by = tokio::time::Instant::now() + time_to_wait(&lease);
            let mut pause = Duration::from_secs(1);
            let first_try = tokio::time::Instant::now();
            let mut told = false;
            let (connected, unreachable) = loop {
                let connected = self
                    .while_placing(self.connect(
                        id,
                        runner_id,
                        &lease,
                        &key,
                        motor_lease::Purpose::Run,
                    ))
                    .await?;
                // A server that restarts, or a computer that changes its network.
                // The server has seen nothing of this job, not even its token, so
                // the same lease can be tried again for as long as it is valid.
                let unreachable = !boat
                    && !hosted_test
                    && matches!(&connected, Err(failure) if failure.server_unreachable());
                if !unreachable {
                    break (connected, false);
                }
                let mut clock = LeaseDeadline::Queue {
                    budget: &mut *budget,
                    storage,
                    job: id,
                };
                clock.set_clock(true, true)?;
                let now = tokio::time::Instant::now();
                let end = start_by
                    .min(now + time_to_wait(&lease))
                    .min(budget.deadline());
                tracing::info!(job_id = %id, attempt, host = %lease.placement.host,
                    "hosted server unreachable; trying it again");
                // A proxy that is in between has a sentence of its own.
                if matches!(&connected, Err(failure) if failure.step == "tls") {
                    told |= self.server_unanswered(&lease.endpoint, first_try);
                }
                self.while_placing(tokio::time::sleep_until(end.min(now + pause)))
                    .await?;
                if tokio::time::Instant::now() >= end {
                    break (connected, true);
                }
                pause = (pause * 2).min(MAX_CONNECT_PAUSE);
            };
            if told {
                self.progress.report_hosted_lease_wait(None);
                self.progress.hosted_connect(state.workspace_slot);
            }
            if connected.is_ok() && budget.runs() {
                budget.pause();
                let saved = budget.saved();
                storage
                    .hosted_update(id, |state| state.queue_budget = Some(saved))
                    .map_err(|_| Error::Broker)?;
            }
            match &connected {
                Ok(_) => tracing::info!(job_id = %id, attempt, "hosted connect succeeded"),
                Err(failure) => {
                    self.wait_answers.lock().unwrap().observe(failure.error);
                    self.proxy_fault
                        .lock()
                        .unwrap()
                        .clone_from(&failure.proxy_fault);
                    tracing::info!(job_id = %id, attempt, code = failure.error.code(), step = failure.step,
                        cause = failure.host_reason.as_deref().unwrap_or(failure.error.code()),
                        host_reason = failure.host_reason.as_deref().unwrap_or(""), "hosted connect failed")
                }
            }
            if connected.is_err() {
                // Without this server the job waits for room again.
                budget.run();
            }
            if matches!(&connected, Err(failure) if matches!(failure.error, Error::HostFull | Error::Capacity))
            {
                self.progress
                    .phase(motor_protocol::ProgressPhase::PlacementWait);
            }
            if boat
                && matches!(&connected, Err(failure) if failure.error == Error::HostFull)
                && !state.run_sent()
            {
                // Boat admits at booking, so release cannot free this grant.
                // A lost finish retires the busy sandbox; only after settlement
                // may a fresh booking use another internal ID. Keep the caller's
                // submission and snapshot, and charge every grant to the same
                // placement limit and queue deadline.
                let settled =
                    tokio::time::timeout_at(budget.deadline(), self.finish_never_ran(id, storage))
                        .await;
                if settled.is_err() {
                    return Err(self.boat_wait_expired());
                }
                if !matches!(settled, Ok(Ok(())))
                    || !storage
                        .job(id)
                        .and_then(|j| j.hosted)
                        .is_some_and(|s| s.finish_done)
                    || attempt >= 2
                {
                    return Err(Error::BoatHostFull);
                }
                self.rebook(
                    id,
                    &mut body,
                    storage,
                    true,
                    Some(budget.saved()),
                    RebookCause::ConnectCapacity(&lease.placement.host),
                )?;
                boat_host_full = true;
                cut_off = Error::BoatHostFull;
                self.wait_rebook(budget.deadline(), cut_off).await?;
                continue 'lease_requests;
            }
            if boat
                && matches!(&connected, Err(failure) if failure.error == Error::Connect)
                && !state.run_sent()
                && attempt < 2
                && Box::pin(ssh_reaches_overflow()).await
            {
                // The sandbox can't be reached, and nothing was sent to it. Its
                // finish as lost retires it, and the job goes back into the line
                // for any machine.
                let settled =
                    tokio::time::timeout_at(budget.deadline(), self.finish_never_ran(id, storage))
                        .await;
                if !matches!(settled, Ok(Ok(())))
                    || !storage
                        .job(id)
                        .and_then(|j| j.hosted)
                        .is_some_and(|s| s.finish_done)
                {
                    return Err(Error::Connect);
                }
                self.rebook(
                    id,
                    &mut body,
                    storage,
                    true,
                    Some(budget.saved()),
                    RebookCause::Unreachable(&lease.placement.host),
                )?;
                self.progress
                    .phase(motor_protocol::ProgressPhase::PlacementWait);
                cut_off = Error::Connect;
                self.wait_rebook(budget.deadline(), cut_off).await?;
                continue 'lease_requests;
            }
            if unreachable {
                if budget.is_spent() {
                    return Err(self.wait_expired(Error::Connect));
                }
                if attempt < 2 {
                    // The lease can't start any more. Its release is owed, and the
                    // job goes back into the line for any server.
                    self.rebook(
                        id,
                        &mut body,
                        storage,
                        false,
                        Some(budget.saved()),
                        RebookCause::Unreachable(&lease.placement.host),
                    )?;
                    cut_off = Error::Connect;
                    self.wait_rebook(budget.deadline(), cut_off).await?;
                    continue 'lease_requests;
                }
                return Err(Error::Connect);
            }
            if !boat
                && matches!(&connected, Err(failure) if matches!(failure.error, Error::HostFull | Error::Capacity))
                && !state.run_sent()
                && state.repository_placement_hint.is_none()
            {
                self.rebook(
                    id,
                    &mut body,
                    storage,
                    false,
                    Some(budget.saved()),
                    RebookCause::ConnectCapacity(&lease.placement.host),
                )?;
                cut_off = connected.err().unwrap().error;
                self.wait_rebook(budget.deadline(), cut_off).await?;
                continue 'lease_requests;
            }
            match connected.map_err(|failure| failure.error) {
                Ok(channel) => {
                    storage
                        .hosted_update(id, |state| {
                            state.placement_wait_ms = Some(
                                placement_started
                                    .elapsed()
                                    .as_millis()
                                    .try_into()
                                    .unwrap_or(u64::MAX),
                            );
                        })
                        .map_err(|_| Error::Broker)?;
                    return Ok((channel, lease));
                }
                Err(e) if lease.ssh.is_some() => return Err(e),
                Err(e @ (Error::HostFull | Error::Capacity)) if hosted_test => return Err(e),
                // The broker's view of the host lags its heartbeats, so it can
                // grant a lease the host then refuses as full. A routed job
                // would have queued on the build server, so it waits for the
                // host instead, within its queue-wait budget, the way it waits
                // out 503 no_capacity. The host stored nothing for the
                // refused token, and the broker keeps the reservation, so
                // asking again with the same job ID and body returns the same
                // placement with a fresh run token, which the host accepts
                // because its issue time is later. These waits are not failed
                // placements, so they don't use up the three placement
                // attempts.
                Err(e @ (Error::HostFull | Error::Capacity)) if capacity_routed => {
                    let retry_at =
                        tokio::time::Instant::now() + Duration::from_millis(HOST_FULL_RETRY_MS);
                    if retry_at >= budget.deadline() {
                        self.while_placing(tokio::time::sleep_until(budget.deadline()))
                            .await?;
                        return Err(self.wait_expired(Error::NoCapacity(HOST_FULL_RETRY_MS)));
                    }
                    storage
                        .hosted_update(id, |state| {
                            state.placement_attempts = state.placement_attempts.saturating_sub(1);
                            state.queue_budget = Some(budget.saved());
                        })
                        .map_err(|_| Error::Broker)?;
                    tracing::info!(job_id = %id, attempt, code = e.code(),
                        retry_after_ms = HOST_FULL_RETRY_MS, "hosted host full; waiting to ask again");
                    cut_off = Error::NoCapacity(HOST_FULL_RETRY_MS);
                    self.while_placing(tokio::time::sleep_until(retry_at))
                        .await?;
                    continue 'lease_requests;
                }
                Err(e) if e.replaceable() && attempt < 2 => continue 'lease_requests,
                Err(e) => return Err(e),
            }
        }
    }
    pub(crate) fn rebook_after_admission_refusal(
        &self,
        id: Uuid,
        storage: &Storage,
        budget: Option<SavedBudget>,
        cause: AdmissionRebook,
    ) -> Result<(), Error> {
        self.rebook_before_run(id, storage, budget, |host| match cause {
            AdmissionRebook::Full => RebookCause::RunnerFull(host),
            AdmissionRebook::Draining => RebookCause::RunnerDraining(host),
        })
    }

    /// Run was never sent, and this server doesn't take it any more.
    pub(crate) fn rebook_after_long_packing(
        &self,
        id: Uuid,
        storage: &Storage,
        budget: Option<SavedBudget>,
    ) -> Result<(), Error> {
        self.rebook_before_run(id, storage, budget, RebookCause::PackedTooLong)
    }

    fn rebook_before_run<'a>(
        &'a self,
        id: Uuid,
        storage: &Storage,
        budget: Option<SavedBudget>,
        cause: impl FnOnce(&'a str) -> RebookCause<'a>,
    ) -> Result<(), Error> {
        let mut body = self.route.lease_request.clone().ok_or(Error::Broker)?;
        body.queue_key.clone_from(&self.route.lease_queue_key);
        let host = &self.route.placement.as_ref().ok_or(Error::Broker)?.host;
        self.rebook(id, &mut body, storage, false, budget, cause(host))
    }

    /// Settles the previous booking of a job that provably never started and
    /// gives the job a fresh one under the same queue key.
    pub(crate) async fn rebook_never_started(
        &self,
        id: Uuid,
        storage: &Storage,
    ) -> Result<(), Error> {
        let Some(mut body) = self.route.lease_request.clone() else {
            // Placement had not yet saved a lease request, so there is no
            // earlier booking to release and the caller's ID is still fresh.
            return if self.route.booked_or_attempted() || self.route.run_sent() {
                Err(Error::Broker)
            } else {
                Ok(())
            };
        };
        let attempted = self.route.booked_or_attempted();
        if self.route.runner_full_rebook && !attempted {
            // The refusal already rotated this booking. Its predecessor is
            // recovered independently; no request has used the new ID yet.
            return Ok(());
        }
        let mut settled = self.route.finish_done || !attempted;
        if !settled
            && !self.route.run_sent()
            && self.route.pending_finish.is_none()
            && !self
                .route
                .placement
                .as_ref()
                .is_some_and(|p| p.is_overflow())
        {
            // A lease reply may have been lost. The broker knows whether it
            // reserved first-party capacity or already admitted a Boat job.
            match self.release_stored(id, storage).await {
                Ok(()) | Err(Error::Released | Error::Finished | Error::NotGranted) => {
                    settled = true
                }
                Err(Error::Admitted) => self
                    .finish_never_ran(id, storage)
                    .await
                    .map_err(|_| Error::Broker)?,
                Err(error) => return Err(error),
            }
            settled |= storage
                .job(id)
                .and_then(|job| job.hosted)
                .is_some_and(|s| s.finish_done);
            if !settled {
                return Err(self.finish_failure());
            }
        } else if !settled
            && (self.route.pending_finish.is_some()
                || self
                    .route
                    .placement
                    .as_ref()
                    .is_some_and(|p| p.is_overflow()))
        {
            self.finish_never_ran(id, storage)
                .await
                .map_err(|_| Error::Broker)?;
            settled = storage
                .job(id)
                .and_then(|job| job.hosted)
                .is_some_and(|s| s.finish_done);
            if !settled {
                return Err(self.finish_failure());
            }
        }
        body.queue_key = self
            .route
            .lease_queue_key
            .clone()
            .or_else(|| Some(id.to_string()));
        let cause = if self.route.run_delivery == RunDelivery::Sent {
            RebookCause::CutUpload
        } else {
            RebookCause::Restart
        };
        self.rebook(id, &mut body, storage, settled, None, cause)
    }

    fn rebook(
        &self,
        id: Uuid,
        body: &mut LeaseRequest,
        storage: &Storage,
        settled: bool,
        budget: Option<SavedBudget>,
        cause: RebookCause<'_>,
    ) -> Result<(), Error> {
        let refused_run = matches!(
            cause,
            RebookCause::RunnerFull(_) | RebookCause::RunnerDraining(_)
        );
        let gate = self.booking_open.as_ref().map(|gate| gate.lock().unwrap());
        // Keep the refusal even if shutdown closed the gate. The write only
        // moves an existing booking to cleanup; a new lease still needs the gate.
        if !refused_run && gate.as_ref().is_some_and(|open| !**open) {
            return Err(Error::Shutdown);
        }
        let old_id = Uuid::parse_str(&body.job_id).map_err(|_| Error::Broker)?;
        body.job_id = Uuid::now_v7().to_string();
        // Transfer ownership before releasing or sending HTTP. A crash can now
        // recover the refused booking without confusing it with the fresh one.
        storage
            .hosted_rebook(id, refused_run, |s| {
                if !settled {
                    s.pending_releases.push(old_id);
                    // Capacity waits are not failed transport attempts.
                    if !matches!(cause, RebookCause::Unreachable(_)) {
                        s.placement_attempts = s.placement_attempts.saturating_sub(1);
                    }
                }
                if matches!(cause, RebookCause::GivenUp | RebookCause::OtherCopy) {
                    // No server failed this job.
                    s.placement_attempts = s.placement_attempts.saturating_sub(1);
                }
                s.lease_request = Some(body.clone());
                s.lease_queue_key.clone_from(&body.queue_key);
                if matches!(cause, RebookCause::Restart | RebookCause::CutUpload) {
                    s.placement_attempts = 0;
                }
                if matches!(cause, RebookCause::CutUpload) {
                    // Settling the old booking may have found its sandbox gone.
                    // That code must not describe the next booking.
                    s.hosted_code = None;
                }
                // A fresh booking did not lose its connection in the restart.
                s.run_delivery = RunDelivery::Unsent;
                s.runner_full_rebook |= refused_run;
                s.queue_budget = budget.or(s.queue_budget);
                s.placement = None;
                s.endpoint = None;
                s.endpoint_spki_sha256 = None;
                s.max_runtime_s = None;
                s.billed_vcpu_ms = None;
                s.billing = BillingStatus::Pending;
                s.finish_done = false;
                s.lease_attempted = false;
                s.retry_iat = None;
                s.replacement_hosts.clear();
            })
            .map_err(|_| Error::Broker)?;
        self.lease_requests
            .store(0, std::sync::atomic::Ordering::Relaxed);
        drop(gate);
        if let Some(recover) = &self.release_recovery {
            recover(id);
        }
        if let RebookCause::ConnectCapacity(host) | RebookCause::RunnerFull(host) = cause {
            tracing::info!(job_id = %id, old_lease_id = %old_id, new_lease_id = %body.job_id,
                host, "hosted capacity refusal; re-booking");
        } else if let RebookCause::RunnerDraining(host) = cause {
            tracing::info!(job_id = %id, old_lease_id = %old_id, new_lease_id = %body.job_id,
                host, "hosted runner draining before admission; re-booking");
        } else if let RebookCause::PackedTooLong(host) = cause {
            tracing::info!(job_id = %id, old_lease_id = %old_id, new_lease_id = %body.job_id,
                host, "hosted booking ended while the files were packed; re-booking");
        } else if let RebookCause::Unreachable(host) = cause {
            tracing::info!(job_id = %id, old_lease_id = %old_id, new_lease_id = %body.job_id,
                host, "hosted machine unreachable; re-booking");
        } else {
            tracing::info!(job_id = %id, old_lease_id = %old_id, new_lease_id = %body.job_id,
                cause = match cause {
                    RebookCause::CutUpload => "cut upload",
                    RebookCause::GivenUp => "the broker gave up the booking",
                    RebookCause::OtherCopy => "another copy of the checkout is free",
                    _ => "restart",
                },
                "re-booking hosted job that never started");
        }
        Ok(())
    }
    /// Whether the job of this client should ask for another copy of its checkout
    /// now. If so, the wait at the broker ends and `leaves_copy` says why.
    fn finds_better_copy(&self, busy: bool) -> bool {
        let mut choice = self.copy_choice.lock().unwrap();
        let Some(choice) = choice.as_mut() else {
            return false;
        };
        let better = choice
            .storage
            .upgrade()
            .is_some_and(|storage| storage.better_checkout_copy(choice.job, busy));
        choice.leaves_busy = better.then_some(busy);
        better
    }
    fn leaves_copy(&self) -> Option<bool> {
        self.copy_choice
            .lock()
            .unwrap()
            .as_mut()?
            .leaves_busy
            .take()
    }
    async fn wait_rebook(
        &self,
        deadline: tokio::time::Instant,
        refusal: Error,
    ) -> Result<(), Error> {
        self.wait_rebook_after(deadline, refusal, None).await
    }

    async fn wait_rebook_after(
        &self,
        deadline: tokio::time::Instant,
        refusal: Error,
        retry_after_ms: Option<u64>,
    ) -> Result<(), Error> {
        let wait = refusal.lease_wait(
            self.progress.hosted_lease_wait_target(),
            WaitHint::default(),
        );
        let hint = self.wait_answers.lock().unwrap().hint.unwrap_or_default();
        self.progress.hosted_rebook_wait(wait, hint);
        let delay_ms = retry_after_ms.unwrap_or_default().max(HOST_FULL_RETRY_MS);
        let retry_at = tokio::time::Instant::now()
            .checked_add(Duration::from_millis(delay_ms))
            .unwrap_or(deadline);
        self.while_placing(tokio::time::sleep_until(retry_at.min(deadline)))
            .await?;
        if retry_at >= deadline {
            return Err(if refusal == Error::BoatHostFull {
                self.boat_wait_expired()
            } else {
                self.wait_expired(refusal)
            });
        }
        Ok(())
    }
    async fn post_ready<T: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &T,
    ) -> Result<R, Error> {
        self.post(path, body).await
    }
    /// Posts until the broker grants or refuses, waiting out `202
    /// provisioning`, retryable `503 no_capacity` and replacement-route
    /// `replace_pending` answers until the deadline. A busy checkout pauses
    /// the job's queue budget until the broker gives another answer. A
    /// lease-route fence returns after Retry-After so placement can switch to replace.
    /// When the deadline passes first, the request in flight is dropped and
    /// the last definite placement or transport answer is returned. Replacement
    /// fences preserve that answer; before any answer, `cut_off` describes the
    /// caller's own wait. Connection failures, lost replies, and transient broker
    /// server errors retry the same body. For the first request of a new job that
    /// takes at most one minute. A job in line goes on until its queue wait ends,
    /// and its clock runs meanwhile.
    async fn post_ready_authorized<T: lease_wait::Body, R: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &T,
        mut bearer: String,
        mut limit: LeaseDeadline<'_>,
        cut_off: Error,
    ) -> Result<R, Error> {
        let mut pending = cut_off;
        let mut transport_deadline = None;
        let mut transport_backoff = Duration::from_secs(1);
        // Whether an earlier job holds the checkout, by the broker's last answer.
        let mut busy = false;
        let mut busy_answers = 0;
        let recovery_probe = matches!(limit, LeaseDeadline::RecoveryProbe);
        let mut boat_deadline = None;
        let mut plain_capacity = false;
        loop {
            if self.cancel_pending() {
                return Err(Error::Cancelled);
            }
            limit.tick()?;
            let request_started = tokio::time::Instant::now();
            let deadline = limit.at().filter(|_| !busy).or(boat_deadline);
            let request_bound = deadline.unwrap_or(request_started + BROKER_TRANSPORT_BUDGET);
            let request_deadline = transport_deadline
                .unwrap_or(request_bound)
                .min(request_bound);
            let queue_known = self.queue_known();
            if path == "/v1/leases" {
                self.lease_requests
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let waiting = if plain_capacity && limit.can_hold(request_started) {
                body.waiting()
            } else {
                None
            };
            plain_capacity = false;
            let reply = {
                let attempt = self.post_attempt(
                    path,
                    waiting.as_ref().unwrap_or(body),
                    bearer,
                    waiting.is_some(),
                    &mut plain_capacity,
                );
                let request = async {
                    if waiting.is_some() {
                        // Include proxy discovery and any account refresh in the
                        // same limit, even if a 401 leads to a second HTTP call.
                        tokio::time::timeout_at(
                            request_started + lease_wait::REQUEST_LIMIT,
                            attempt,
                        )
                        .await
                        .unwrap_or(Err(Error::BrokerTransport))
                    } else {
                        attempt.await
                    }
                };
                tokio::pin!(request);
                tokio::select! {
                    biased;
                    reply = &mut request => Some(reply),
                    _ = self.cancelled() => {
                        if waiting.is_some() {
                            Some(Box::pin(self.cancel_held(&limit, request)).await)
                        } else {
                            // A short request may already have booked a machine. Record
                            // the grant before letting cancellation settle it.
                            Some(request.await)
                        }
                    },
                    _ = tokio::time::sleep_until(request_deadline) => None,
                }
            };
            if waiting.is_some() && !self.cancel_pending() && limit.disable_if_unsupported(&reply) {
                bearer = Box::pin(self.bearer_in_line(&mut limit, pending)).await?;
                continue;
            }
            let reply = match reply {
                Some(Err(Error::HostFull | Error::Capacity)) if cut_off == Error::BoatHostFull => {
                    Some(Err(Error::NoCapacity(HOST_FULL_RETRY_MS)))
                }
                reply => reply,
            };
            let was_busy = busy;
            if !matches!(limit, LeaseDeadline::Fixed(_)) {
                match &reply {
                    Some(Err(Error::WorkspaceBusy(_))) => {
                        busy = true;
                        boat_deadline = None;
                    }
                    // Nobody knows whether the checkout is still busy.
                    None | Some(Err(Error::BrokerTransport)) => busy &= recovery_probe,
                    Some(_) => busy = false,
                }
                // A grant stops the clock for good and is stored with that.
                limit.set_clock(!busy, !matches!(&reply, Some(Ok(_))))?;
            }
            let unanswered = match &reply {
                None => deadline != Some(request_deadline),
                Some(Err(error)) => outage::is_outage(*error),
                Some(Ok(_)) => false,
            };
            let outage_ended = !unanswered && reply.is_some() && self.answered();
            if let Some(Err(error)) = &reply {
                let hint = {
                    let mut answers = self.wait_answers.lock().unwrap();
                    answers.observe(*error);
                    answers.hint.unwrap_or_default()
                };
                let mut wait = error.lease_wait(self.progress.hosted_lease_wait_target(), hint);
                let offer = self.first_offer().filter(|_| wait.is_some());
                if let (Some(wait), Some(id)) = (&mut wait, offer) {
                    wait_hint::append_first_offer(&mut wait.text, id);
                }
                // An answer that gives no wait of its own can still end the one
                // shown: the checkout is free, or the broker's queue is unknown.
                let queue_withdrawn = queue_known && hint.queue.is_none();
                if wait.is_some() || queue_withdrawn || outage_ended || (was_busy && !busy) {
                    self.progress.report_hosted_lease_wait(wait);
                    self.progress.report_placement_hint(hint);
                }
                if let Some(id) = offer {
                    self.progress.offer_first(&wait_hint::first_offer(id));
                }
            } else if outage_ended || (was_busy && !busy) {
                self.progress.report_hosted_lease_wait(None);
            }
            if self.cancel_pending() && !matches!(&reply, Some(Ok(_))) {
                return Err(Error::Cancelled);
            }
            if unanswered && self.is_in_line() && matches!(limit, LeaseDeadline::Queue { .. }) {
                // The broker may have booked the lease before its reply was lost,
                // and it keeps the job's age under its queue key. So the same body
                // goes out again.
                pending = Error::BrokerTransport;
                let deadline = limit.at().unwrap_or(request_bound);
                let retry_at =
                    (tokio::time::Instant::now() + self.unanswered(pending)).min(deadline);
                #[cfg(test)]
                tracing::info!(path, "hosted broker outage wait");
                self.while_placing(tokio::time::sleep_until(retry_at))
                    .await?;
                limit.tick()?;
                if tokio::time::Instant::now() >= limit.at().unwrap_or(deadline) {
                    return Err(self.wait_expired(pending));
                }
                bearer = Box::pin(self.bearer_in_line(&mut limit, pending)).await?;
                continue;
            }
            match reply {
                None if deadline != Some(request_deadline) => {
                    return Err(Error::BrokerTransport);
                }
                None => return Err(self.wait_expired(pending)),
                Some(Err(Error::BrokerTransport))
                    if recovery_probe && deadline.is_none() && !was_busy =>
                {
                    return Err(Error::BrokerTransport);
                }
                Some(Err(Error::BrokerTransport)) => {
                    // The broker may have booked the lease before its reply was
                    // lost or failed. Reuse the exact body, including job_id and
                    // requester key, without spending another host-placement
                    // attempt or extending the transport window.
                    let retry_deadline = *transport_deadline
                        .get_or_insert(request_started + BROKER_TRANSPORT_BUDGET);
                    let retry_deadline = retry_deadline.min(request_bound);
                    pending = Error::BrokerTransport;
                    self.progress
                        .phase(motor_protocol::ProgressPhase::PlacementWait);
                    let retry_at =
                        (tokio::time::Instant::now() + transport_backoff).min(retry_deadline);
                    #[cfg(test)]
                    tracing::info!(path, "hosted broker transport retry wait");
                    self.while_placing(tokio::time::sleep_until(retry_at))
                        .await?;
                    if tokio::time::Instant::now() >= retry_deadline {
                        return Err(if deadline == Some(retry_deadline) {
                            self.wait_expired(pending)
                        } else {
                            pending
                        });
                    }
                    transport_backoff = (transport_backoff * 2).min(Duration::from_secs(8));
                    bearer = self
                        .placement_bearer(retry_deadline, || Error::BrokerTransport)
                        .await?;
                }
                Some(Err(
                    error @ (Error::Provisioning(_)
                    | Error::NoCapacity(_)
                    | Error::WorkspaceBusy(_)
                    | Error::ReplacePending(_)),
                )) => {
                    let now = tokio::time::Instant::now();
                    if recovery_probe {
                        // With no queue budget left, only a busy checkout or an
                        // accepted Boat claim can justify another request.
                        match error {
                            Error::WorkspaceBusy(_) => {}
                            Error::Provisioning(_) => {
                                boat_deadline.get_or_insert(now + BOAT_PROVISIONING_WINDOW);
                            }
                            _ => return Err(error),
                        }
                    }
                    let deadline = limit.at().filter(|_| !busy).or(boat_deadline);
                    // A definite broker answer ends the transport outage; capacity
                    // and provisioning retain their independent queue-wait budget.
                    transport_deadline = None;
                    transport_backoff = Duration::from_secs(1);
                    let retry_after_ms = if let Error::ReplacePending(delay) = error {
                        delay.max(MIN_PROVISIONING_RETRY_MS)
                    } else {
                        bounded_provisioning_retry_ms(error.retry_after_ms().unwrap())
                    };
                    pending = match error {
                        Error::NoCapacity(_) => Error::NoCapacity(retry_after_ms),
                        Error::WorkspaceBusy(_) => Error::WorkspaceBusy(retry_after_ms),
                        Error::ReplacePending(_) => Error::ReplacePending(retry_after_ms),
                        _ => Error::Provisioning(retry_after_ms),
                    };
                    let retry_at = now
                        .checked_add(Duration::from_millis(retry_after_ms))
                        .unwrap_or_else(|| deadline.unwrap_or(now + BROKER_TRANSPORT_BUDGET));
                    // Held-clock tests must observe a parsed reply and a fixed
                    // wake time before advancing time; a server-side send is too early.
                    #[cfg(test)]
                    tracing::info!(path, "hosted broker retry wait");
                    if let Some(deadline) = deadline.filter(|deadline| retry_at >= *deadline) {
                        self.while_placing(tokio::time::sleep_until(deadline))
                            .await?;
                        return Err(self.wait_expired(pending));
                    }
                    self.while_placing(tokio::time::sleep_until(retry_at))
                        .await?;
                    if path == "/v1/leases" && matches!(error, Error::ReplacePending(_)) {
                        return Err(pending);
                    }
                    // A clear no: this booking has no server, and none is on its way.
                    busy_answers = match error {
                        Error::WorkspaceBusy(_) => busy_answers + 1,
                        _ => 0,
                    };
                    if path == "/v1/leases"
                        && matches!(error, Error::NoCapacity(_) | Error::WorkspaceBusy(_))
                        && self.finds_better_copy(busy_answers >= BUSY_ANSWERS)
                    {
                        return Err(pending);
                    }
                    if matches!(limit, LeaseDeadline::Queue { .. }) {
                        bearer = Box::pin(self.bearer_in_line(&mut limit, pending)).await?;
                        busy &= !limit.clock_runs();
                        continue;
                    }
                    let bearer_deadline = deadline
                        .unwrap_or_else(|| tokio::time::Instant::now() + BROKER_TRANSPORT_BUDGET);
                    bearer = self
                        .placement_bearer(bearer_deadline, || {
                            if deadline.is_none() {
                                Error::BrokerTransport
                            } else {
                                self.wait_expired(pending)
                            }
                        })
                        .await?;
                }
                Some(result) => return result,
            }
        }
    }
    /// `job` is the caller's job ID, for logs; `id` is the current booking's.
    async fn connect(
        &self,
        job: Uuid,
        id: Uuid,
        lease: &Lease,
        key: &SigningKey,
        purpose: motor_lease::Purpose,
    ) -> Result<Channel, Box<tls::ConnectFailure>> {
        #[cfg(test)]
        if let Some(connector) = &self.connector {
            let pipe = connector
                .connect(id)
                .await
                .map_err(|_| tls::ConnectFailure::at("test transport", Error::Connect))?;
            return Channel::from_hosted(pipe)
                .await
                .map_err(|_| tls::ConnectFailure::at("test hello", Error::Connect));
        }
        if lease.ssh.is_some() {
            let claims = tls::claims(id, lease, key, purpose)
                .map_err(|e| tls::ConnectFailure::at("claims", e))?;
            tokio::time::timeout(Duration::from_secs(60), async {
                let pipe = ssh::connect(job, lease, key)
                    .await
                    .map_err(|e| tls::ConnectFailure::at("ssh", e))?;
                tls::authenticate(pipe, lease, key, &claims).await
            })
            .await
            .unwrap_or_else(|_| Err(tls::ConnectFailure::at("timeout", Error::Connect)))
        } else {
            // On the heap, because placement nests deeply around it and a test's
            // thread has 2 MiB of stack.
            Box::pin(tls::connect(id, lease, key, purpose)).await
        }
    }
}
fn broker_transport_reply(path: &str, status: u16, code: Option<&str>) -> bool {
    let lease_path = path == "/v1/leases"
        || path
            .strip_prefix("/v1/leases/")
            .and_then(|lease| lease.split_once('/'))
            .is_some_and(|(_, action)| matches!(action, "replace" | "reattach" | "release"));
    lease_path
        && (matches!(status, 500 | 502 | 504)
            || (status == 503
                && !matches!(
                    code,
                    Some("no_capacity" | "workspace_busy" | "replace_pending" | "capacity")
                )))
}

/// Whether the broker's answer didn't arrive, or only a part of it. The broker
/// may have acted already, so only the same request may follow. A connection that
/// is kept from the job before can break unnoticed, while the computer sleeps or
/// changes its network, and then fails only after the request was written.
fn broker_reply_lost(error: &reqwest::Error) -> bool {
    // reqwest reports a body that broke off as undecodable, like a whole body that
    // isn't JSON. Only the cause tells them apart.
    let broke_off = error.is_decode()
        && std::error::Error::source(error).is_some_and(|cause| !cause.is::<serde_json::Error>());
    error.is_connect() || error.is_timeout() || error.is_request() || error.is_body() || broke_off
}

fn broker_reply_error(error: reqwest::Error) -> Error {
    if broker_reply_lost(&error) {
        Error::BrokerTransport
    } else {
        Error::Broker
    }
}
fn requester() -> Result<SigningKey, Error> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| Error::Auth)?;
    Ok(SigningKey::from_bytes(&bytes))
}
pub(crate) async fn wait_after_iat(iat: u64) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let target = Duration::from_secs(iat.saturating_add(1));
    if target > now {
        tokio::time::sleep(target - now).await;
    }
}

#[cfg(test)]
mod boat_only_tests;
#[cfg(test)]
pub(crate) mod boat_tests;
#[cfg(all(test, target_os = "linux"))]
mod relay_close_tests;
// The endpoint inside an overflow sandbox runs only on Linux.
#[cfg(all(test, unix))]
mod sandbox_tests;
#[cfg(all(test, target_os = "linux"))]
mod tenant_heartbeat_tests;
#[cfg(test)]
pub(crate) mod tests;
