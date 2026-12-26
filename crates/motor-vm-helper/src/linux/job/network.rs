use super::*;
use crate::linux::tenant_network::{self, Tap};

pub(super) trait Access: Send + Sync {
    fn lock(&self) -> Result<tenant_network::lock::Guard>;
    fn try_lock(&self) -> Result<Option<tenant_network::lock::Guard>>;
    fn tenants(&self) -> Result<Vec<Tap>>;
    /// Renders the whole policy from tenants and jobs read under the lock.
    fn install(&self) -> Result<()>;
    fn create_namespace(&self, id: &str) -> Result<PathBuf>;
    fn reconcile_namespaces(&self, retained: &BTreeSet<String>) -> Result<()>;
    fn remove_namespace(&self, id: &str) -> Result<()>;
    fn ensure(&self, id: &str, tap: &Tap) -> Result<()>;
    fn egress_bytes(&self, tap: &Tap) -> Result<Option<u64>>;
    fn remove(&self, id: &str, tap: &Tap, lock: &tenant_network::lock::Guard) -> Result<()>;
}

pub(super) struct System(pub Config);

impl Access for System {
    fn lock(&self) -> Result<tenant_network::lock::Guard> {
        tenant_network::lock::acquire()
    }
    fn try_lock(&self) -> Result<Option<tenant_network::lock::Guard>> {
        tenant_network::lock::try_acquire()
    }
    fn tenants(&self) -> Result<Vec<Tap>> {
        tenant_taps(Path::new(REGISTRATIONS))
    }
    fn install(&self) -> Result<()> {
        // Read the registrations inside the same hold of the flock as the
        // jobs, so the rendered policy matches both.
        tenant_network::install_registered_taps(|| tenant_taps(Path::new(REGISTRATIONS)), &self.0)?
            .require_ready()
    }
    fn create_namespace(&self, id: &str) -> Result<PathBuf> {
        namespace::create(id)
    }
    fn reconcile_namespaces(&self, retained: &BTreeSet<String>) -> Result<()> {
        namespace::reconcile(retained)
    }
    fn remove_namespace(&self, id: &str) -> Result<()> {
        namespace::remove(id)
    }
    fn ensure(&self, id: &str, tap: &Tap) -> Result<()> {
        namespace::connect(id, tap)
    }
    fn egress_bytes(&self, tap: &Tap) -> Result<Option<u64>> {
        tenant_network::optional_egress_bytes(tap)
    }
    fn remove(&self, id: &str, tap: &Tap, lock: &tenant_network::lock::Guard) -> Result<()> {
        namespace::disconnect(id, tap)?;
        tenant_network::remove_allocated_locked(tap, lock)?;
        // The host owns the NAT mapping; the job namespace tracks forwarding
        // too. Retire both before the durable allocation can be reused.
        super::conntrack::flush(tap.tap_index)
    }
}

/// Older versions registered one long-lived VM per account here. Nothing
/// writes the folder now, but a registered TAP interface and its firewall
/// rules may still exist, so no job may take its index.
pub(in crate::linux) const REGISTRATIONS: &str = "/etc/motor-vm-helper/tenants";

/// Installs the policy once at startup. An unusable uplink leaves every gate
/// closed and is reported, not returned as an error.
pub(in crate::linux) fn install_at_startup(
    config: &Config,
) -> Result<tenant_network::NetworkReadiness> {
    tenant_network::install_registered_taps(|| tenant_taps(Path::new(REGISTRATIONS)), config)
}

fn registered_tap(json: &str) -> Result<Tap> {
    #[derive(Deserialize)]
    struct Registration {
        tap_index: u8,
    }
    let Registration { tap_index } = serde_json::from_str(json)
        .map_err(|error| Error(format!("invalid tenant registry: {error}")))?;
    Ok(Tap {
        tap_index,
        uid: crate::config::OLD_TAP_OWNERS.start + u32::from(tap_index),
    })
}

fn tenant_taps(root: &Path) -> Result<Vec<Tap>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut taps = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        taps.push(registered_tap(&std::io::read_to_string(
            fs::trusted_file(&path)?,
        )?)?);
    }
    tenant_network::validate_taps(&taps)?;
    Ok(taps)
}

pub(super) fn read_records(root: &Path) -> Result<Vec<Record>> {
    if !root.try_exists()? {
        return Ok(Vec::new());
    }
    fs::trusted(root, &std::fs::symlink_metadata(root)?)?;
    let mut records = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let json = std::io::read_to_string(fs::trusted_file(&path)?)?;
        let record = decode_record(&path, &json)?;
        record.start.validate()?;
        if path.file_stem().and_then(|s| s.to_str()) != Some(&record.start.job_id) {
            return Err(Error("job record identity mismatch".into()));
        }
        records.push(record);
    }
    Ok(records)
}

fn decode_record(path: &Path, json: &str) -> Result<Record> {
    serde_json::from_str(json).map_err(|error| {
        if serde_json::from_str::<serde_json::Value>(json).is_ok_and(|value| {
            matches!(value["start"]["kind"].as_str(), Some("fill" | "base_build"))
        }) {
            return Error(format!(
                "{} is a retired fill execution record; delete it while the helper is stopped after a drain",
                path.display()
            ));
        }
        Error(format!("invalid job record {}: {error}", path.display()))
    })
}

#[cfg(test)]
#[test]
fn an_older_registration_reserves_its_tap_whatever_else_it_holds() {
    let tap = registered_tap(
        r#"{"disk":"/var/lib/motor-vm/tenants/a/disk.img","image_version":"v1","tap_index":7}"#,
    )
    .unwrap();
    assert_eq!((tap.tap_index, tap.uid), (7, 400007));
    assert_eq!(allocate(&[tap], Vec::new()).unwrap(), 1);
    let first = registered_tap(r#"{"tap_index":1}"#).unwrap();
    assert_eq!(allocate(&[first], Vec::new()).unwrap(), 2);
    assert!(registered_tap("{}").is_err());
}

#[cfg(test)]
#[test]
fn retired_execution_record_names_the_file_and_requires_operator_cleanup() {
    let path = Path::new("/var/lib/motor-vm/jobs/retired.json");
    let mut record = serde_json::to_value(super::tests::record()).unwrap();
    assert!(decode_record(path, &record.to_string()).is_ok());
    for kind in ["fill", "base_build"] {
        record["start"]["kind"] = kind.into();
        let error = decode_record(path, &record.to_string()).unwrap_err().0;
        assert!(error.contains("/var/lib/motor-vm/jobs/retired.json"));
        assert!(error.contains("retired fill execution record"));
        assert!(error.contains("delete it while the helper is stopped after a drain"));
    }
    record["start"]["kind"] = "unknown".into();
    let error = decode_record(path, &record.to_string()).unwrap_err().0;
    assert!(error.contains("invalid job record"));
    assert!(!error.contains("delete it"));
}

pub(in crate::linux) fn check_capacity(job_count: u32, tenants: usize) -> Result<()> {
    if u64::from(job_count) + tenants as u64 > 254 {
        return Err(Error(format!(
            "job_vms.uid_count {job_count} + registered tenants {tenants} exceeds TAP range 254"
        )));
    }
    Ok(())
}

pub(in crate::linux) fn check_startup(
    config: &crate::config::Config,
    registries: &Path,
    records: &Path,
) -> Result<()> {
    let tenants = tenant_taps(registries)?;
    if let Some(settings) = &config.job_vms {
        check_capacity(settings.uid_count, tenants.len())?;
    }
    // Parsing is read-only. Adopting records also inspects live cgroups and
    // reconciles resources, so that remains part of the real service startup.
    read_records(records)?;
    Ok(())
}

/// The lowest free TAP index beside those of older registrations and of jobs.
pub(super) fn allocate(tenants: &[Tap], jobs: Vec<Tap>) -> Result<u8> {
    let mut taps = tenants.to_vec();
    taps.extend(jobs);
    tenant_network::validate_taps(&taps)?;
    (1..=254)
        .find(|index| taps.iter().all(|tap| tap.tap_index != *index))
        .ok_or_else(|| Error("no free job TAP index in range 1..254".into()))
}
