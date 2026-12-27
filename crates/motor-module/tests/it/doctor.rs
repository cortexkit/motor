use cortexkit_doctor::{
    runner, CheckOutput, EvidenceValue, FixClass, FixResult, LogSource, Mode, PathCategory,
};
use cortexkit_doctor_conformance::{Adapter, Outcome};
use cortexkit_test_support::{ckdev_binary, ScratchDir};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

const STORE: &str = "cortexkit/motor/store.db.ck-motor";
const EPOCH: &str = "00000000-0000-4000-8000-000000000001";
const TORN: &[u8] = b"partially appended";

fn program() -> PathBuf {
    ckdev_binary(Path::new(env!("CARGO_BIN_EXE_ck-motor")))
}

fn fixture(data: &Path, version: u8, journal: &[u8]) -> io::Result<PathBuf> {
    let store = data.join(STORE);
    for subdir in ["history", "git-deps", "spools"] {
        fs::create_dir_all(store.join(subdir))?;
    }
    fs::write(store.join("lease"), b"untouched lease contents")?;
    fs::write(store.join("history/index"), b"unrelated history")?;
    fs::write(
        store.join("state.json"),
        format!(
            r#"{{"jobs":{{}},"snapshots":{{}},"_journal":{{"version":{version},"epoch":"{EPOCH}","seq":0}}}}"#
        ),
    )?;
    fs::write(
        store.join(format!("journal-{EPOCH}-00000000000000000001.jsonl")),
        journal,
    )?;
    Ok(store)
}

fn frame(epoch: &str, seq: u64) -> Vec<u8> {
    let payload = format!(r#"{{"epoch":"{epoch}","seq":{seq},"delta":{{}}}}"#);
    format!("{:x}\t{payload}\n", Sha256::digest(payload.as_bytes())).into_bytes()
}

fn options(data: &Path) -> runner::Options {
    runner::Options::new()
        .with_data_home(data)
        .with_config_home(data.join("config"))
}

fn quick(data: &Path) -> CheckOutput {
    runner::check(program(), Mode::Quick, &options(data)).unwrap()
}

fn expect_store_finding<'a>(output: &'a CheckOutput, id: &str) -> &'a cortexkit_doctor::Finding {
    let findings: Vec<_> = output
        .findings()
        .iter()
        .filter(|finding| finding.id().as_str().starts_with("store."))
        .collect();
    assert_eq!(findings.len(), 1, "{output:?}");
    let finding = findings[0];
    assert_eq!(finding.id().as_str(), id);
    assert_eq!(finding.fix().class(), FixClass::None);
    finding
}

fn expect_no_store_findings(output: &CheckOutput) {
    // The test runner's volume may legitimately have less than 5 GiB free.
    assert!(
        output
            .findings()
            .iter()
            .all(|finding| finding.id().as_str() == "disk.low_space"),
        "{output:?}"
    );
}

#[test]
fn missing_store_is_informational_and_offers_no_fix() {
    let data = ScratchDir::new("motor-doctor-missing");
    let output = quick(&data);
    let finding = expect_store_finding(&output, "store.missing");
    assert_eq!(finding.severity(), cortexkit_doctor::Severity::Info);
    assert!(finding.evidence().is_empty());
    assert!(!data.join(STORE).exists());

    let result = runner::fix(
        program(),
        finding.id(),
        &format!("sha256:{}", "0".repeat(64)),
        1_000,
        Mode::Quick,
        &options(&data),
    )
    .unwrap();
    assert_eq!(result.result(), FixResult::Refused);
    assert_eq!(result.code(), Some("plan_changed"));
}

#[test]
fn the_doctor_adds_causes_only_for_readers_that_ask_for_them() {
    let data = ScratchDir::new("motor-doctor-readers");
    let missing = |reads: Option<&str>| {
        let mut command = std::process::Command::new(program());
        command
            .args(["doctor", "check", "--json"])
            .env("XDG_DATA_HOME", data.path())
            .env("XDG_CONFIG_HOME", data.path())
            .env("XDG_STATE_HOME", data.path())
            .env_remove("CORTEXKIT_DOCTOR_READS");
        if let Some(reads) = reads {
            command.env("CORTEXKIT_DOCTOR_READS", reads);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "store.missing")
            .unwrap()
            .clone()
    };
    let old = missing(None);
    assert!(old.get("causes").is_none());
    assert_eq!(missing(Some("finding-extras/v1")), old);
    let mut current = missing(Some("finding-extras/v1,causes/v1"));
    assert_eq!(
        current.as_object_mut().unwrap().remove("causes").unwrap(),
        serde_json::json!([{"code":"job_store_not_created", "group":"not_found"}])
    );
    assert_eq!(current, old);
}

#[test]
fn healthy_store_has_no_store_findings() {
    let data = ScratchDir::new("motor-doctor-healthy");
    fixture(&data, 1, &frame(EPOCH, 1)).unwrap();
    expect_no_store_findings(&quick(&data));
}

#[test]
fn checkpoint_that_does_not_parse_is_unreadable() {
    let data = ScratchDir::new("motor-doctor-bad-checkpoint");
    let store = fixture(&data, 1, &frame(EPOCH, 1)).unwrap();
    fs::write(store.join("state.json"), b"not JSON").unwrap();
    assert_unreadable(&data, &store, "checkpoint_not_json");
}

#[test]
fn corrupt_checksum_or_intact_record_with_wrong_sequence_or_epoch_is_unreadable() {
    let interior = [b"bad checksum\n".as_slice(), &frame(EPOCH, 2)].concat();
    for journal in [
        interior,
        frame(EPOCH, 2),
        frame("00000000-0000-4000-8000-000000000002", 1),
    ] {
        let data = ScratchDir::new("motor-doctor-bad-journal");
        let store = fixture(&data, 1, &journal).unwrap();
        assert_unreadable(&data, &store, "journal_corrupt");
    }
}

fn assert_unreadable(data: &Path, store: &Path, reason: &str) {
    let output = quick(data);
    let finding = expect_store_finding(&output, "store.unreadable");
    assert_eq!(finding.severity(), cortexkit_doctor::Severity::Error);
    let [path, code] = finding.evidence() else {
        panic!("missing evidence: {finding:?}")
    };
    assert_eq!(path.name(), "store");
    assert_eq!(
        path.value(),
        &EvidenceValue::Path {
            category: PathCategory::Data,
            path: store.to_str().unwrap().into()
        }
    );
    assert_eq!(code.name(), "reason");
    assert_eq!(code.value(), &EvidenceValue::Code(reason.into()));
}

#[test]
fn unsupported_newer_checkpoint_version_reports_both_versions() {
    let data = ScratchDir::new("motor-doctor-newer");
    fixture(&data, 2, &frame(EPOCH, 1)).unwrap();
    let output = quick(&data);
    let finding = expect_store_finding(&output, "store.newer_than_program");
    assert_eq!(finding.severity(), cortexkit_doctor::Severity::Error);
    let [store, program] = finding.evidence() else {
        panic!("missing versions: {finding:?}")
    };
    assert_eq!(store.name(), "store_format");
    assert_eq!(store.value(), &EvidenceValue::Count(2));
    assert_eq!(program.name(), "program_format");
    assert_eq!(program.value(), &EvidenceValue::Count(1));
}

fn contents(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_owned();
            if entry.file_type().unwrap().is_dir() {
                out.insert(relative, None);
                walk(root, &path, out);
            } else {
                // Windows lets nobody read a file while it is locked.
                let bytes = match fs::read(path) {
                    Err(error)
                        if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
                    {
                        None
                    }
                    result => Some(result.unwrap()),
                };
                out.insert(relative, bytes);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[test]
fn check_leaves_torn_tail_and_entire_leased_store_unchanged() {
    let data = ScratchDir::new("motor-doctor-live-store");
    let store = fixture(&data, 1, &[frame(EPOCH, 1).as_slice(), TORN].concat()).unwrap();
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(store.join("lease"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&lease).unwrap();
    let before = contents(&store);

    let quick = quick(&data);
    expect_no_store_findings(&quick);
    assert_eq!(contents(&store), before, "quick check changed the store");
    let full = runner::check(program(), Mode::Full, &options(&data)).unwrap();
    assert_eq!(quick, full);
    assert_eq!(contents(&store), before, "full check changed the store");
    drop(lease);
}

struct DoctorAdapter(PathBuf);

impl Adapter for DoctorAdapter {
    fn program(&self) -> &Path {
        &self.0
    }

    fn seed(&mut self, data: &Path, config: &Path) -> io::Result<()> {
        fixture(data, 1, &[frame(EPOCH, 1).as_slice(), TORN].concat())?;
        fs::write(config.join("sentinel"), b"untouched config contents")
    }
}

#[test]
fn doctor_v1_conformance() {
    let results = cortexkit_doctor_conformance::run(&mut DoctorAdapter(program()));
    for rule in results {
        if rule.name.starts_with("fix.") {
            assert!(matches!(rule.outcome, Outcome::Skipped { .. }), "{rule:?}");
        } else {
            assert_eq!(rule.outcome, Outcome::Passed, "{rule:?}");
        }
        println!("{}: {:?}", rule.name, rule.outcome);
    }
    let module = motor_module::module::manifest("motor");
    assert!(module
        .capabilities
        .unwrap()
        .provides
        .iter()
        .any(|name| name == "doctor/v1"));
    let manifest = runner::manifest(
        program(),
        &options(&ScratchDir::new("motor-doctor-manifest")),
    )
    .unwrap();
    assert_eq!(manifest.module_id().as_str(), "motor");
    assert_eq!(manifest.logs(), [LogSource::run(manifest.module_id())]);
}
