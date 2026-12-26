use crate::{Error, Result};
use serde::{de::IgnoredAny, Deserialize};
use std::{collections::BTreeMap, net::Ipv4Addr, path::PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobVms {
    pub uid_base: u32,
    pub uid_count: u32,
    /// Aggregate ceiling leaves memory reserved for host services. VM leaves
    /// deliberately have no memory limit, so account-shared persistent-memory
    /// (virtio-pmem) image pages are not reclaimed against one VM's limit.
    pub memory_max_bytes: u64,
    /// Root-controlled ceiling for sparse workspace provisioning. Missing means
    /// creation is disabled, rather than accepting an unbounded host request.
    #[serde(default)]
    pub workspace_disk_max_bytes: Option<u64>,
    /// Root-owned repository allowlists, keyed by the workspace's account.
    #[serde(default)]
    pub fixed_path_repositories: BTreeMap<String, Vec<String>>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Root's registered host identity for independent Job token verification.
    #[serde(default)]
    pub host_id: Option<String>,
    /// Only this root-owned file may override the broker's signing-key endpoint.
    #[serde(default)]
    pub jwks_url: Option<String>,
    #[serde(default)]
    pub job_vms: Option<JobVms>,
    #[serde(default)]
    pub uplink: String,
    #[serde(default = "missing_public_ipv4")]
    pub public_ipv4: Ipv4Addr,
    pub allowed_uids: Vec<u32>,
    pub socket_gid: u32,
    pub jailer: PathBuf,
    pub firecracker: PathBuf,
    // Installed configs still contain these settings, which only older
    // versions used. Accept and ignore them, so an upgrade needs no rewrite.
    pub uid_base: Option<IgnoredAny>,
    pub job_account_range: Option<IgnoredAny>,
    pub slots: Option<IgnoredAny>,
    pub loader: Option<IgnoredAny>,
    pub job_snapshot: Option<IgnoredAny>,
    pub scan_snapshot: Option<IgnoredAny>,
    pub hugepages_per_slot: Option<IgnoredAny>,
    pub agent_port: Option<IgnoredAny>,
    pub proxy_port: Option<IgnoredAny>,
    pub proxy_for_jobs: Option<IgnoredAny>,
}
/// Owners of the TAP interfaces that older versions registered, one per index.
/// Such an interface may still exist, so no job VM runs under these uids.
pub(crate) const OLD_TAP_OWNERS: std::ops::Range<u32> = 400000..400256;

fn missing_public_ipv4() -> Ipv4Addr {
    Ipv4Addr::UNSPECIFIED
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        self.validate_resources()?;
        self.validate_network()
    }

    pub(crate) fn validate_network(&self) -> Result<()> {
        if !valid_uplink(&self.uplink) || !public_ipv4(self.public_ipv4) {
            return Err(Error(format!(
                "invalid uplink {} or public IPv4 address",
                if self.uplink.is_empty() {
                    "<missing>"
                } else {
                    &self.uplink
                }
            )));
        }
        Ok(())
    }

    pub(crate) fn validate_resources(&self) -> Result<()> {
        if self
            .host_id
            .as_deref()
            .is_some_and(|id| !motor_lease::valid_name(id))
        {
            return Err(Error("invalid helper host_id".into()));
        }
        if let Some(url) = &self.jwks_url {
            let url =
                reqwest::Url::parse(url).map_err(|_| Error("invalid helper jwks_url".into()))?;
            let loopback = url
                .host_str()
                .and_then(|host| {
                    host.trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .ok()
                })
                .is_some_and(|ip| ip.is_loopback());
            if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
            {
                return Err(Error("invalid helper jwks_url".into()));
            }
        }
        if let Some(jobs) = &self.job_vms {
            jobs.validate_fixed_path_repositories()?;
            let jobs_end = jobs
                .uid_base
                .checked_add(jobs.uid_count)
                .ok_or_else(|| Error("job VMM uid range overflow".into()))?;
            if jobs.uid_base == 0
                || jobs.uid_count == 0
                || jobs.memory_max_bytes == 0
                || jobs.memory_max_bytes % 4096 != 0
                || (jobs.uid_base < OLD_TAP_OWNERS.end && OLD_TAP_OWNERS.start < jobs_end)
                || self
                    .allowed_uids
                    .iter()
                    .any(|uid| (jobs.uid_base..jobs_end).contains(uid))
            {
                return Err(Error(
                    "invalid or overlapping job VMM uid range or memory ceiling".into(),
                ));
            }
            if jobs
                .workspace_disk_max_bytes
                .is_some_and(|maximum| maximum == 0 || maximum % 512 != 0)
            {
                return Err(Error(
                    "workspace_disk_max_bytes must be positive and sector aligned".into(),
                ));
            }
            #[cfg(target_os = "linux")]
            crate::linux::job::validate_fixed_path_boot_command_lines(jobs)?;
        }
        if self.allowed_uids.is_empty() || self.allowed_uids.contains(&0) {
            return Err(Error(
                "allowed_uids must name at least one uid and never root".into(),
            ));
        }
        for path in [&self.jailer, &self.firecracker] {
            if !path.is_absolute() {
                return Err(Error("helper config paths must be absolute".into()));
            }
        }
        Ok(())
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn deprecated_fields(&self) -> Vec<&'static str> {
        [
            ("uid_base", self.uid_base),
            ("job_account_range", self.job_account_range),
            ("slots", self.slots),
            ("loader", self.loader),
            ("job_snapshot", self.job_snapshot),
            ("scan_snapshot", self.scan_snapshot),
            ("hugepages_per_slot", self.hugepages_per_slot),
            ("agent_port", self.agent_port),
            ("proxy_port", self.proxy_port),
            ("proxy_for_jobs", self.proxy_for_jobs),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.map(|_| name))
        .collect()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn warn_deprecated_fields(&self) {
        static WARNING: std::sync::Once = std::sync::Once::new();
        let fields = self.deprecated_fields();
        if !fields.is_empty() {
            WARNING.call_once(|| {
                eprintln!(
                    "motor-vm-helper: deprecated config fields ignored: {}",
                    fields.join(", ")
                );
            });
        }
    }
}
impl JobVms {
    pub(crate) fn validate_fixed_path_repositories(&self) -> Result<()> {
        for (account, roots) in &self.fixed_path_repositories {
            crate::job::validate_account_subject(account)?;
            let mut seen = std::collections::BTreeSet::new();
            for root in roots {
                if (root == "*" && roots.len() != 1)
                    || (root != "*" && !std::path::Path::new(root).is_absolute())
                    || root.chars().any(char::is_whitespace)
                    || root.contains('\0')
                    || !seen.insert(root)
                {
                    return Err(Error(
                        "job_vms.fixed_path_repositories requires distinct absolute roots without whitespace, or '*' alone".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}
pub(crate) fn valid_uplink(value: &str) -> bool {
    (1..=15).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value != "any"
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && value != "."
        && value != ".."
        && value != "lo"
}

fn public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 198 && (b == 18 || b == 19)))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_key_endpoint_requires_https_except_numeric_loopback() {
        let mut config = job_config();
        assert!(config.host_id.is_none());
        assert!(config.jwks_url.is_none());
        for url in [
            "https://runners.cortexkit.io/.well-known/jwks.json",
            "http://127.0.0.1:1234/keys",
            "http://[::1]:1234/keys",
        ] {
            config.jwks_url = Some(url.into());
            config.validate_resources().unwrap();
        }
        for url in [
            "http://example.com/keys",
            "http://localhost/keys",
            "http://192.0.2.1/keys",
            "file:///keys",
            "https://user:password@example.com/keys",
            "https://example.com/keys#fragment",
        ] {
            config.jwks_url = Some(url.into());
            assert!(config
                .validate_resources()
                .unwrap_err()
                .0
                .contains("jwks_url"));
        }
        config.jwks_url = None;
        for id in ["", "boat:sandbox", "host/other"] {
            config.host_id = Some(id.into());
            assert!(config
                .validate_resources()
                .unwrap_err()
                .0
                .contains("host_id"));
        }
    }

    fn job_config() -> Config {
        let mut config: Config =
            serde_json::from_str(include_str!("../fixtures/helper.json")).unwrap();
        config.job_vms = Some(JobVms {
            uid_base: 500000,
            uid_count: 128,
            memory_max_bytes: 4096,
            workspace_disk_max_bytes: Some(512),
            fixed_path_repositories: Default::default(),
        });
        config
    }

    #[test]
    fn job_workspace_maximum_must_be_positive_and_sector_aligned_when_enabled() {
        let mut config = job_config();
        for maximum in [None, Some(512), Some(1024)] {
            config.job_vms.as_mut().unwrap().workspace_disk_max_bytes = maximum;
            config.validate_resources().unwrap();
        }
        for maximum in [0, 1, 511, 513, u64::MAX] {
            config.job_vms.as_mut().unwrap().workspace_disk_max_bytes = Some(maximum);
            assert!(config
                .validate_resources()
                .unwrap_err()
                .0
                .contains("workspace_disk_max_bytes"));
        }
    }

    #[test]
    fn job_uid_pool_excludes_both_edges_of_the_older_tap_owners() {
        let mut config = job_config();
        for (base, count) in [(399999, 1), (400256, 1)] {
            let jobs = config.job_vms.as_mut().unwrap();
            jobs.uid_base = base;
            jobs.uid_count = count;
            config.validate_resources().unwrap();
        }
        for (base, count) in [(399999, 2), (400000, 1), (400255, 1)] {
            let jobs = config.job_vms.as_mut().unwrap();
            jobs.uid_base = base;
            jobs.uid_count = count;
            assert!(config.validate_resources().is_err());
        }
    }

    #[test]
    fn job_fixed_path_map_defaults_off_and_accepts_roots_or_wildcard_per_subject() {
        let account = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let org = "org:01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let settings: JobVms = serde_json::from_value(serde_json::json!({
            "uid_base": 500000, "uid_count": 128, "memory_max_bytes": 4096
        }))
        .unwrap();
        assert!(settings.fixed_path_repositories.is_empty());
        let mut config = job_config();
        for map in [
            serde_json::json!({}),
            serde_json::json!({account: []}),
            serde_json::json!({account: ["/home/repo", "/Users/repo"], org: ["*"]}),
        ] {
            config.job_vms.as_mut().unwrap().fixed_path_repositories =
                serde_json::from_value(map).unwrap();
            config.validate_resources().unwrap();
        }
    }

    #[test]
    fn job_fixed_path_map_refuses_malformed_subjects_roots_and_json_shapes() {
        let account = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let mut config = job_config();
        for map in [
            serde_json::json!({"account-1": ["/repo"]}),
            serde_json::json!({"acct:bad": ["/repo"]}),
            serde_json::json!({"user:01ARZ3NDEKTSV4RRFFQ69G5FAV": ["/repo"]}),
            serde_json::json!({account: [""]}),
            serde_json::json!({account: ["relative"]}),
            serde_json::json!({account: ["/repo", "/repo"]}),
            serde_json::json!({account: ["*", "/repo"]}),
            serde_json::json!({account: ["*", "*"]}),
            serde_json::json!({account: ["/with space"]}),
            serde_json::json!({account: ["/with\t tab"]}),
            serde_json::json!({account: ["/with\nnewline"]}),
            serde_json::json!({account: ["/with\u{2003}space"]}),
            serde_json::json!({account: ["/with\0nul"]}),
        ] {
            config.job_vms.as_mut().unwrap().fixed_path_repositories =
                serde_json::from_value(map.clone()).unwrap();
            assert!(config.validate_resources().is_err(), "accepted {map}");
        }
        for map in [
            serde_json::json!([]),
            serde_json::json!(null),
            serde_json::json!({account: "*"}),
            serde_json::json!({account: [1]}),
        ] {
            let settings = serde_json::json!({
                "uid_base": 500000, "uid_count": 128, "memory_max_bytes": 4096,
                "fixed_path_repositories": map
            });
            assert!(serde_json::from_value::<JobVms>(settings).is_err());
        }
    }
}
