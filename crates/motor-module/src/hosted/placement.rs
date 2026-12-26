//! Map the broker's lease to a connection and a separate display label.
use super::Error;
use motor_lease::LeaseResponse;
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::BTreeSet, net::SocketAddrV4, ops::Deref, sync::Mutex};

pub(crate) const FIRST_PARTY: &str = "first_party";

/// What the CLI shows of a hosted job. It travels beside every record, so it
/// holds nothing that grows with the job, such as its recorded terminal.
#[derive(Deserialize, Serialize)]
pub(crate) struct DirectHostedDisplay {
    #[serde(default)]
    pub run_sent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<motor_lease::Placement>,
    pub workspace_slot: Option<u8>,
    pub max_runtime_s: Option<u64>,
    billed_vcpu_ms: Option<u64>,
    billing: super::BillingStatus,
}

impl DirectHostedDisplay {
    /// `hide_names` leaves out the server of a macOS or Windows job.
    pub(crate) fn new(route: &super::HostedJobState, hide_names: bool) -> Self {
        Self {
            run_sent: route.run_sent(),
            placement: route.placement.clone().filter(|_| !hide_names),
            workspace_slot: route.workspace_slot,
            max_runtime_s: route.max_runtime_s,
            billed_vcpu_ms: route.billed_vcpu_ms,
            billing: route.billing,
        }
    }

    pub(crate) fn billed_line(&self) -> String {
        super::billed_line(self.billed_vcpu_ms, self.billing)
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ssh {
    pub endpoint: String,
    pub host_key: String,
    pub user: String,
}

#[derive(Clone)]
pub(crate) struct Lease {
    pub response: LeaseResponse,
    // Display metadata only; transport selection still uses the validated lease.
    provider: Option<String>,
    pub ssh: Option<Ssh>,
    pub runner_port: Option<u16>,
}
impl Deref for Lease {
    type Target = LeaseResponse;
    fn deref(&self) -> &Self::Target {
        &self.response
    }
}
/// The members of a lease reply that this ck-motor knows. A newer broker can send
/// more.
const KNOWN: [&str; 12] = [
    "lease_id",
    "job_id",
    "placement",
    "endpoint",
    "endpoint_spki_sha256",
    "job_token",
    "token_expires_at_ms",
    "max_s",
    "reserved_vcpu_ms",
    "provider",
    "ssh",
    "runner_port",
];

/// Takes out what this ck-motor doesn't know and logs each name once.
fn drop_unknown(reply: &mut serde_json::Map<String, serde_json::Value>) {
    static LOGGED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    reply.retain(|name, _| {
        let known = KNOWN.contains(&name.as_str());
        let mut logged = LOGGED.lock().unwrap();
        // The names come from outside, so they and their number have limits.
        if !known && motor_lease::valid_name(name) && logged.len() < 32 && !logged.contains(name) {
            tracing::info!(
                name,
                "a lease reply has a member that this ck-motor doesn't know"
            );
            logged.insert(name.clone());
        }
        known
    });
}

impl<'de> Deserialize<'de> for Lease {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let mut value = serde_json::Value::deserialize(de)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| serde::de::Error::custom("lease object"))?;
        drop_unknown(object);
        let provider = object.remove("provider");
        let ssh = object.remove("ssh");
        let runner_port = object.remove("runner_port");
        let boat = provider.as_ref().and_then(|p| p.as_str()) == Some("boat");
        if provider.is_some()
            && !boat
            && provider.as_ref().and_then(|p| p.as_str()) != Some("first_party")
        {
            return Err(serde::de::Error::custom("unsupported provider"));
        }
        if boat {
            object.entry("endpoint").or_insert(serde_json::json!(""));
            object
                .entry("endpoint_spki_sha256")
                .or_insert(serde_json::json!(""));
        } else if ssh.is_some() || runner_port.is_some() {
            return Err(serde::de::Error::custom(
                "SSH placement requires Boat provider",
            ));
        }
        let lease = Self {
            response: serde_json::from_value(value).map_err(serde::de::Error::custom)?,
            provider: provider
                .as_ref()
                .and_then(|p| p.as_str())
                .map(str::to_owned),
            ssh: ssh
                .map(serde_json::from_value)
                .transpose()
                .map_err(serde::de::Error::custom)?,
            runner_port: runner_port
                .map(serde_json::from_value)
                .transpose()
                .map_err(serde::de::Error::custom)?,
        };
        if boat {
            lease
                .validate_ssh()
                .map_err(|_| serde::de::Error::custom("invalid Boat placement"))?;
        }
        Ok(lease)
    }
}
impl Lease {
    /// SSH details and the host prefix agree on a valid lease. Check both
    /// because even a booking the client can't use must go back to the broker
    /// so the machine becomes available again.
    pub(crate) fn is_overflow(&self) -> bool {
        self.ssh.is_some() || self.placement.is_overflow()
    }

    pub(crate) fn caller_placement(&self) -> Option<cortexkit_exec_remote_types::Placement> {
        // The broker names a provider only for Boat; a lease without one is a
        // registered first-party host (see the deserializer above).
        let provider = self.provider.as_deref().unwrap_or(FIRST_PARTY);
        caller_placement(Some(provider), Some(&self.placement.host))
    }

    fn validate_ssh(&self) -> Result<(), Error> {
        let ssh = self.ssh.as_ref().ok_or(Error::Auth)?;
        let endpoint: SocketAddrV4 = ssh.endpoint.parse().map_err(|_| Error::Auth)?;
        if endpoint.port() == 0
            || self.runner_port.is_none_or(|p| p == 0)
            || ssh.user.is_empty()
            || ssh.user.starts_with('-')
            || !ssh
                .user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || self
                .placement
                .vm
                .as_ref()
                .is_none_or(|vm| self.placement.host != format!("boat:{vm}"))
        {
            return Err(Error::Auth);
        }
        let key = ssh_key::PublicKey::from_openssh(&ssh.host_key).map_err(|_| Error::Auth)?;
        if !key.algorithm().is_ed25519() || ssh.host_key.contains(['\r', '\n']) {
            return Err(Error::Auth);
        }
        Ok(())
    }
}

fn caller_placement(
    provider: Option<&str>,
    host: Option<&str>,
) -> Option<cortexkit_exec_remote_types::Placement> {
    use cortexkit_exec_remote_types::Placement;
    let provider = provider?;
    if matches!(provider, "boat" | "overflow") {
        return Some(Placement::new("overflow"));
    }
    let mut placement = Placement::new(provider);
    if let Some(host) = host {
        placement = placement.with_host(host);
    }
    Some(placement)
}

/// The runner's settlement label, including the host used to verify a reply.
pub(crate) fn terminal_placement(placement: &motor_lease::Placement) -> String {
    if placement.is_overflow() {
        format!("boat/{}", placement.vm.as_deref().unwrap_or_default())
    } else {
        format!("{FIRST_PARTY}/{}", placement.host)
    }
}

/// Keep runner diagnostics useful without disclosing native runner names.
pub(crate) fn redact_names(text: &mut String, route: &super::HostedJobState) {
    let mut names: Vec<_> = route
        .placement
        .iter()
        .chain(&route.repository_placement_hint)
        .flat_map(|p| std::iter::once(p.host.as_str()).chain(p.vm.as_deref()))
        .chain(route.replacement_hosts.iter().map(String::as_str))
        .filter(|name| !name.is_empty())
        .collect();
    // Handle a host name that is a prefix of a VM name (or vice versa).
    names.sort_unstable_by_key(|name| std::cmp::Reverse(name.len()));
    for name in names {
        if text.contains(name) {
            *text = text.replace(name, "***");
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Finish {
    pub outcome: String,
    pub run_ms: u64,
    /// Absent means not measured. Stored with the body, because the broker
    /// refuses a repeated report whose reading differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_probe: Option<CpuProbe>,
}

/// How long one fixed calculation took on the job's Boat machine right before
/// the command started. The broker uses it to give up slow machines, never for
/// billing: it comes from inside the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CpuProbe {
    pub wall_us: u64,
    pub cpu_us: u64,
}
impl CpuProbe {
    /// The runner reports the reading only in the text of its evidence, as
    /// `machine[...,probe_us=<wall>/<cpu>]`. Anything else is no reading: the
    /// broker refuses the whole report over a malformed one.
    fn from_evidence(detail: &str) -> Option<Self> {
        let (_, machine) = detail.split_once(" machine[")?;
        let (machine, _) = machine.split_once(']')?;
        let (wall, cpu) = machine
            .split(',')
            .find_map(|field| field.strip_prefix("probe_us="))?
            .split_once('/')?;
        let micros = |text: &str| text.parse().ok().filter(|us| *us > 0);
        Some(Self {
            wall_us: micros(wall)?,
            cpu_us: micros(cpu)?,
        })
    }
}

impl Finish {
    pub(crate) fn from_terminal(terminal: &motor_protocol::TerminalRecord, max_s: u64) -> Self {
        use motor_protocol::{Killed, Outcome};
        let outcome = match (&terminal.killed, &terminal.outcome) {
            (Some(Killed::Deadline), _) => "timeout",
            (Some(Killed::Cancel), _) | (_, Outcome::Cancelled) => "cancelled",
            (_, Outcome::Exit { .. }) => "exit",
            (_, Outcome::Signal { .. }) => "signal",
            _ => "lost",
        };
        Self {
            outcome: outcome.into(),
            run_ms: terminal.wall_ms.min(max_s.saturating_mul(1000)),
            cpu_probe: terminal
                .refusal_detail
                .as_deref()
                .and_then(CpuProbe::from_evidence),
        }
    }
}

#[derive(Deserialize)]
pub(super) struct FinishReply {
    pub job_id: String,
    pub settled_vcpu_ms: u64,
    pub released_vcpu_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use motor_protocol::Accepted;
    use serde_json::{json, Value};
    use uuid::Uuid;

    #[test]
    fn a_finish_carries_the_processor_reading_only_when_it_is_whole() {
        let body = |detail: Option<&str>| {
            let mut terminal = motor_protocol::TerminalRecord::new(
                Uuid::now_v7(),
                motor_protocol::Outcome::Exit { code: 0 },
                85_000,
                0,
                0,
            );
            terminal.refusal_detail = detail.map(str::to_owned);
            serde_json::to_string(&Finish::from_terminal(&terminal, 100)).unwrap()
        };
        let evidence = |probe: &str| {
            format!("rule=retained_exit; io[stall_ms=1] machine[steal_permille_since_boot=5,steal_permille_during_job=unavailable,probe_us={probe}] ExecMainCode=0")
        };
        // The broker compares a repeated report byte for byte.
        let vectors: Value = serde_json::from_str(include_str!(
            "../../../motor-lease/contracts/cloud/cpu-probe.json"
        ))
        .unwrap();
        assert_eq!(
            body(Some(&evidence("81234/80990"))),
            vectors["finished"]["request"]["body_bytes"]
        );
        let without = r#"{"outcome":"exit","run_ms":85000}"#;
        for probe in ["unavailable", "0/80990", "81234/0", "81234", "81234/x"] {
            assert_eq!(body(Some(&evidence(probe))), without, "{probe}");
        }
        assert_eq!(
            body(Some("io[stall_ms=1] machine[steal_permille_since_boot=5]")),
            without
        );
        assert_eq!(body(None), without);
    }

    fn first_party_grant(provider: Option<&str>) -> Lease {
        let mut grant = json!({
            "lease_id": "lease-1", "job_id": Uuid::nil().to_string(),
            "placement": { "host": "host-a", "vm": null },
            "endpoint": "127.0.0.1:9443", "endpoint_spki_sha256": "key",
            "job_token": "token", "token_expires_at_ms": 1000,
            "max_s": 60, "reserved_vcpu_ms": 120000
        });
        if let Some(provider) = provider {
            grant["provider"] = json!(provider);
        }
        serde_json::from_value(grant).unwrap()
    }

    #[test]
    fn first_party_grant_has_caller_host() {
        let lease = first_party_grant(Some("first_party"));
        let accepted =
            Accepted::new(Uuid::nil(), 0).with_placement(lease.caller_placement().unwrap());
        assert_eq!(
            serde_json::to_value(accepted).unwrap()["placement"],
            json!({ "provider": "first_party", "host": "host-a" })
        );
    }

    #[test]
    fn boat_grant_has_overflow_without_caller_host() {
        let vector: Value = serde_json::from_str(include_str!(
            "../../../motor-lease/contracts/cloud/boat-lease.json"
        ))
        .unwrap();
        let lease: Lease =
            serde_json::from_value(vector["booked"]["reply"]["body"].clone()).unwrap();
        let accepted =
            Accepted::new(Uuid::nil(), 0).with_placement(lease.caller_placement().unwrap());
        assert_eq!(
            serde_json::to_value(accepted).unwrap()["placement"],
            json!({ "provider": "overflow" })
        );
    }

    /// Real first-party grants carry no provider field (only Boat grants do;
    /// see contracts/cloud/boat-lease.json), so a grant without one must still
    /// name its registered host.
    #[test]
    fn providerless_grant_is_a_first_party_host() {
        let accepted = Accepted::new(Uuid::nil(), 0)
            .with_placement(first_party_grant(None).caller_placement().unwrap());
        assert_eq!(
            serde_json::to_value(accepted).unwrap()["placement"],
            json!({ "provider": "first_party", "host": "host-a" })
        );
    }

    #[test]
    fn display_mapping_without_a_provider_is_absent() {
        assert!(caller_placement(None, Some("host-a")).is_none());
    }

    #[test]
    fn display_mapping_preserves_other_provider_names_and_optional_hosts() {
        for host in [Some("host-b"), None] {
            let placement = caller_placement(Some("future_provider"), host).unwrap();
            let mut expected = json!({ "provider": "future_provider" });
            if let Some(host) = host {
                expected["host"] = json!(host);
            }
            assert_eq!(serde_json::to_value(placement).unwrap(), expected);
        }
    }

    #[test]
    fn accepted_without_placement_omits_field_and_round_trips_bytes() {
        let bytes = br#"{"job_id":"00000000-0000-0000-0000-000000000000","queue_position":0}"#;
        let accepted: Accepted = serde_json::from_slice(bytes).unwrap();
        assert!(accepted.placement().is_none());
        let encoded = serde_json::to_vec(&accepted).unwrap();
        let value: Value = serde_json::from_slice(&encoded).unwrap();
        assert!(value.get("placement").is_none());
        assert_eq!(encoded, bytes);
        assert_eq!(
            serde_json::to_vec(&Accepted::new(Uuid::nil(), 0)).unwrap(),
            bytes
        );
    }
}

#[cfg(test)]
mod newer_reply_tests {
    use super::*;

    fn reply() -> serde_json::Value {
        serde_json::json!({
            "lease_id": "lease", "job_id": "job",
            "placement": {"host": "host-1", "vm": null},
            "endpoint": "192.0.2.1:8443", "endpoint_spki_sha256": "pin",
            "job_token": "a.b.c", "token_expires_at_ms": 1, "max_s": 60, "reserved_vcpu_ms": 1,
        })
    }

    #[test]
    fn members_of_a_newer_broker_are_ignored_and_named_once() {
        let logs = crate::logging::Captured::default();
        let _guard = crate::logging::scoped(logs.clone());
        let expected = serde_json::from_value::<Lease>(reply()).unwrap().response;
        for _ in 0..2 {
            let mut newer = reply();
            newer["queue_place_for_test"] = serde_json::json!({"ahead": 3});
            let read = serde_json::from_value::<Lease>(newer).unwrap().response;
            assert!(read == expected);
        }
        assert_eq!(logs.text().matches("queue_place_for_test").count(), 1);
        assert!(!logs.text().contains("ahead"));
        // A member that ck-motor needs can't be missing.
        let mut without = reply();
        without.as_object_mut().unwrap().remove("job_token");
        assert!(serde_json::from_value::<Lease>(without).is_err());
    }

    #[test]
    fn every_member_that_ck_motor_reads_is_known() {
        let response = serde_json::from_value::<Lease>(reply()).unwrap().response;
        for name in serde_json::to_value(response)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
        {
            assert!(KNOWN.contains(&name.as_str()), "{name}");
        }
    }
}
