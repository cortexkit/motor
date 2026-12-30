use crate::causes;
use crate::storage::{kept_records, verify_store, StoreDamage, StoreIssue, FORMAT_VERSION};
use cortexkit_causes::{Cause, Value};
use cortexkit_doctor::{
    module::{self, CheckError, FixOutcome, FixRefusal, PreflightError},
    DecodeError, Evidence, EvidenceValue, Finding, FindingId, Fix, PathCategory, Severity,
};
use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

const MANIFEST: &str = include_str!("../doctor-manifest.json");
// The installed module ID is motor; the ck-motor suffix names the store format.
const STORE: &str = "cortexkit/motor/store.db.ck-motor";
const MIN_FREE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

pub fn run(args: &[impl AsRef<OsStr>]) -> ExitCode {
    module::run(
        args,
        |_| {
            check(&data_home().ok_or(CheckError)?, |path| {
                fs2::available_space(path)
            })
        },
        // There are no automated repairs. The helper refuses a fix before
        // preflight unless a finding offers a repair plan with a matching digest.
        |_| Err(PreflightError::Failed),
        |_| FixOutcome::refused(FixRefusal::PlanChanged),
        MANIFEST,
    )
}

/// `ck doctor` names the folder on Unix.
#[cfg(unix)]
fn data_home() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Without a name from `ck doctor`, it is the folder the module itself uses.
#[cfg(windows)]
fn data_home() -> Option<PathBuf> {
    crate::config::data_home().ok()
}

pub(crate) fn check(
    data_home: &Path,
    available_space: impl FnOnce(&Path) -> io::Result<u64>,
) -> Result<Vec<Finding>, CheckError> {
    let store = data_home.join(STORE);
    let volume_dir = nearest_directory(&store).map_err(|_| CheckError)?;
    let resolved = if volume_dir.starts_with(data_home) {
        // Do not inspect a store redirected outside the runner's data home.
        let home = data_home.canonicalize().map_err(|_| CheckError)?;
        let volume = volume_dir.canonicalize().map_err(|_| CheckError)?;
        if !volume.starts_with(home) {
            return Err(CheckError);
        }
        Some(volume)
    } else {
        None
    };
    let store_finding = if volume_dir != store {
        Some(finding(
            "store.missing",
            causes::JOB_STORE_NOT_CREATED.cause(),
            Severity::Info,
            "Remote Builds hasn't started on this computer yet, so there's nothing to check.",
            [],
        ))
    } else {
        verify_store(resolved.as_deref().ok_or(CheckError)?)
            .map_err(|_| CheckError)?
            .map(|issue| match issue {
                StoreIssue::Damaged(damage @ StoreDamage::CheckpointNotJson) => {
                    unreadable(&store, damage, "checkpoint_not_json")
                }
                StoreIssue::Damaged(damage @ StoreDamage::JournalCorrupt) => {
                    unreadable(&store, damage, "journal_corrupt")
                }
                StoreIssue::CheckpointMissing => finding(
                    "store.checkpoint_missing",
                    causes::JOB_STORE_MISSING.cause(),
                    Severity::Error,
                    "Remote Builds lost the main file of its job store and no longer knows this computer's earlier jobs. At its next start it keeps what is left in another folder and begins a new store.",
                    [("store", store_path(&store))],
                ),
                StoreIssue::Damaged(damage @ StoreDamage::NewerFormat(version)) => finding(
                    "store.newer_than_program",
                    damage.reason().cause(),
                    Severity::Error,
                    "Remote Builds' job store was written by a newer build, so this build won't start on it. Run `ck upgrade` to install the newest release.",
                    [
                        ("store_format", EvidenceValue::Count(version.into())),
                        ("program_format", EvidenceValue::Count(FORMAT_VERSION.into())),
                    ],
                ),
            })
    };

    // Looks only beside a store that passed the check of its location above.
    let kept_finding = if volume_dir == store {
        kept_records(&store).map_err(|_| CheckError)?
    } else {
        None
    }
    .map(|kept| {
        finding(
            "store.records_kept",
            kept_records_cause(&kept),
            Severity::Warning,
            "Remote Builds lost its job store's main file and began a new store, so it no longer knows this computer's earlier jobs. What was left is in the named folder, which you can delete.",
            [("folder", store_path(&kept))],
        )
    });

    let free_bytes = available_space(volume_dir).map_err(|_| CheckError)?;
    let disk_finding = (free_bytes < MIN_FREE_BYTES).then(|| {
        finding(
            "disk.low_space",
            causes::LOW_DISK_SPACE.cause()
                .with_value("free", Value::size(free_bytes))
                .with_value("minimum", Value::size(MIN_FREE_BYTES)),
            Severity::Warning,
            "Less than 5 GB is free where Remote Builds keeps its files; uploads of large checkouts can fail until space is freed.",
            [
                ("store", store_path(&store)),
                ("free_bytes", EvidenceValue::Bytes(free_bytes)),
                ("threshold_bytes", EvidenceValue::Bytes(MIN_FREE_BYTES)),
            ],
        )
    });
    store_finding
        .into_iter()
        .chain(kept_finding)
        .chain(disk_finding)
        .collect::<Result<_, _>>()
        .map_err(|_| CheckError)
}

fn nearest_directory(path: &Path) -> io::Result<&Path> {
    for candidate in path.ancestors() {
        match fs::metadata(candidate) {
            Ok(metadata) if metadata.is_dir() => return Ok(candidate),
            Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

fn unreadable(store: &Path, damage: StoreDamage, reason: &str) -> Result<Finding, DecodeError> {
    finding(
        "store.unreadable",
        damage.reason().cause(),
        Severity::Error,
        "Remote Builds can't open its build history, so it starts no builds; send a doctor report so it can be recovered without losing running builds.",
        [("store", store_path(store)), ("reason", EvidenceValue::Code(reason.into()))],
    )
}

/// A phone needs the folder name, not the computer's private path. The local
/// check also recognizes renamed folders by prefix, so send only the names
/// that the store itself writes (a time and an optional collision number).
fn kept_records_cause(kept: &Path) -> Cause {
    let cause = causes::JOB_RECORDS_KEPT.cause();
    let Some(name) = kept.file_name().and_then(OsStr::to_str) else {
        return cause;
    };
    let Some(suffix) = name.strip_prefix("store.db.ck-motor.kept-") else {
        return cause;
    };
    let Some((stamp, rest)) = suffix.split_once('Z') else {
        return cause;
    };
    let numbered = rest.strip_prefix('-').is_some_and(|n| {
        n.len() <= 10
            && n.bytes().all(|b| b.is_ascii_digit())
            && n.parse::<u32>().is_ok_and(|v| v >= 2)
    });
    let pattern = b"0000-00-00T00-00-00.000";
    if (rest.is_empty() || numbered)
        && stamp.len() == pattern.len()
        && stamp
            .bytes()
            .zip(pattern)
            .all(|(b, &p)| b == p || p == b'0' && b.is_ascii_digit())
    {
        return cause.with_value("folder", Value::name(name));
    }
    cause
}

fn store_path(store: &Path) -> EvidenceValue {
    EvidenceValue::Path {
        category: PathCategory::Data,
        path: store.to_string_lossy().into_owned(),
    }
}

fn finding(
    id: &str,
    cause: Cause,
    severity: Severity,
    summary: &str,
    evidence: impl IntoIterator<Item = (&'static str, EvidenceValue)>,
) -> Result<Finding, DecodeError> {
    let evidence = evidence
        .into_iter()
        .map(|(name, value)| Evidence::new(name, value))
        .collect::<Result<_, _>>()?;
    Finding::new(
        FindingId::new(id)?,
        severity,
        summary,
        evidence,
        Fix::none(false),
    )?
    .with_causes(vec![cause])
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_doctor::CheckOutput;
    use cortexkit_test_support::ScratchDir;

    const EPOCH: &str = "00000000-0000-4000-8000-000000000001";

    fn assert_finding(finding: &Finding, id: &str, severity: Severity, summary: &str) {
        assert_eq!(finding.id().as_str(), id);
        assert_eq!(finding.severity(), severity, "{id}");
        assert_eq!(finding.summary(), summary, "{id}");
        let expected = match id {
            "store.missing" => "job_store_not_created",
            "store.checkpoint_missing" => "job_store_missing",
            "store.newer_than_program" => "job_store_newer",
            "store.records_kept" => "job_records_kept",
            "store.unreadable" => "job_store_unreadable",
            "disk.low_space" => "low_disk_space",
            _ => panic!("unexpected finding {id}"),
        };
        let wire = serde_json::to_value(finding).unwrap();
        let [entry] = wire["causes"].as_array().unwrap().as_slice() else {
            panic!("expected one cause for {id}: {wire}");
        };
        assert_eq!(entry["code"], expected);
        assert!(entry.get("started").is_none());
        let cause: Cause = serde_json::from_value(entry.clone()).unwrap();
        causes::list().allows(&cause).unwrap();
    }

    fn write_checkpoint(store: &Path, version: u8) {
        let checkpoint = serde_json::json!({
            "jobs": {},
            "snapshots": {},
            "_journal": {"version": version, "epoch": EPOCH, "seq": 0},
        });
        fs::write(store.join("state.json"), checkpoint.to_string()).unwrap();
    }

    #[test]
    fn disk_warning_uses_available_bytes_and_the_nearest_existing_directory() {
        let data = ScratchDir::new("motor-doctor-disk");
        let volume = data.join("cortexkit");
        fs::create_dir(&volume).unwrap();
        let findings = check(&data, |path| {
            assert_eq!(path, volume);
            Ok(123)
        })
        .unwrap();
        let [missing, warning] = findings.as_slice() else {
            panic!("expected a missing store and low disk space: {findings:?}")
        };
        assert_finding(
            missing,
            "store.missing",
            Severity::Info,
            "Remote Builds hasn't started on this computer yet, so there's nothing to check.",
        );
        assert_eq!(warning.id().as_str(), "disk.low_space");

        let store = data.join(STORE);
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("state.json"), br#"{"jobs":{},"snapshots":{}}"#).unwrap();
        let findings = check(&data, |path| {
            assert_eq!(path, store);
            Ok(123)
        })
        .unwrap();
        let [warning] = findings.as_slice() else {
            panic!("expected one warning: {findings:?}")
        };
        assert_finding(
            warning,
            "disk.low_space",
            Severity::Warning,
            "Less than 5 GB is free where Remote Builds keeps its files; \
             uploads of large checkouts can fail until space is freed.",
        );
        assert_eq!(
            warning.evidence()[0].value(),
            &store_path(&data.join(STORE))
        );
        assert_eq!(warning.evidence()[1].value(), &EvidenceValue::Bytes(123));
        assert_eq!(
            serde_json::to_value(warning).unwrap()["causes"][0]["values"],
            serde_json::json!({"free": 123, "minimum": 5_368_709_120_u64}),
        );
        assert_eq!(
            warning.evidence()[2].value(),
            &EvidenceValue::Bytes(5_368_709_120)
        );
        println!(
            "{}",
            serde_json::to_string(&CheckOutput::new(findings).unwrap()).unwrap()
        );

        let healthy = check(&data, |path| {
            assert_eq!(path, store);
            Ok(5_368_709_120)
        })
        .unwrap();
        assert!(healthy.is_empty());
    }

    #[test]
    fn a_store_without_its_main_file_is_a_problem_before_and_after_the_next_start() {
        use crate::storage::Storage;

        let data = ScratchDir::new("motor-doctor-missing-checkpoint");
        let store = data.join(STORE);
        let found = || check(&data, |_| Ok(MIN_FREE_BYTES)).unwrap();
        let path = |finding: &Finding| {
            let [evidence] = finding.evidence() else {
                panic!("expected one path: {finding:?}")
            };
            let EvidenceValue::Path { path, .. } = evidence.value() else {
                panic!("expected a path: {finding:?}")
            };
            PathBuf::from(path)
        };
        // A first start that failed leaves an empty segment and nothing else.
        fs::create_dir_all(&store).unwrap();
        let segment = store.join(format!("journal-{EPOCH}-00000000000000000001.jsonl"));
        fs::write(&segment, b"").unwrap();
        assert!(found().is_empty());

        fs::write(&segment, b"records").unwrap();
        let [missing]: [Finding; 1] = found().try_into().unwrap();
        assert_finding(
            &missing,
            "store.checkpoint_missing",
            Severity::Error,
            "Remote Builds lost the main file of its job store and no longer knows this computer's earlier jobs. \
             At its next start it keeps what is left in another folder and begins a new store.",
        );
        assert_eq!(path(&missing), store);

        drop(Storage::open(&store).unwrap());
        let [kept]: [Finding; 1] = found().try_into().unwrap();
        assert_finding(
            &kept,
            "store.records_kept",
            Severity::Warning,
            "Remote Builds lost its job store's main file and began a new store, so it no longer knows this computer's earlier jobs. \
             What was left is in the named folder, which you can delete.",
        );
        let facts = serde_json::to_value(&kept).unwrap();
        let kept = path(&kept);
        let folder = kept.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            facts["causes"][0]["values"],
            serde_json::json!({"folder": folder})
        );
        let numbered = format!("{folder}-2");
        let cause = kept_records_cause(&kept.with_file_name(&numbered));
        assert_eq!(
            serde_json::to_value(cause).unwrap()["values"]["folder"],
            numbered
        );
        for name in [
            "store.db.ck-motor.kept-personal",
            folder.trim_end_matches('Z'),
            &format!("{folder}-personal"),
        ] {
            let renamed = kept_records_cause(&kept.with_file_name(name));
            assert!(serde_json::to_value(renamed)
                .unwrap()
                .get("values")
                .is_none());
        }
        assert_eq!(
            fs::read(kept.join(segment.file_name().unwrap())).unwrap(),
            b"records"
        );
        fs::remove_dir_all(kept).unwrap();
        assert!(found().is_empty());
    }

    #[test]
    fn a_bad_checkpoint_or_corrupt_journal_makes_the_store_unreadable() {
        let data = ScratchDir::new("motor-doctor-unreadable");
        let store = data.join(STORE);
        fs::create_dir_all(&store).unwrap();
        let assert_unreadable = |expected_reason: &str| {
            let findings = check(&data, |_| Ok(MIN_FREE_BYTES)).unwrap();
            let [finding]: [Finding; 1] = findings.try_into().unwrap();
            assert_finding(
                &finding,
                "store.unreadable",
                Severity::Error,
                "Remote Builds can't open its build history, so it starts no builds; \
                 send a doctor report so it can be recovered without losing running builds.",
            );
            let [_, reason] = finding.evidence() else {
                panic!("expected store and reason evidence: {finding:?}")
            };
            assert_eq!(reason.name(), "reason");
            assert_eq!(reason.value(), &EvidenceValue::Code(expected_reason.into()));
        };

        fs::write(store.join("state.json"), b"not JSON").unwrap();
        assert_unreadable("checkpoint_not_json");

        write_checkpoint(&store, FORMAT_VERSION);
        // A bad frame must have bytes after it, or it is treated as an interrupted append.
        let segment = store.join(format!("journal-{EPOCH}-00000000000000000001.jsonl"));
        fs::write(segment, b"corrupt frame\nnext frame\n").unwrap();
        assert_unreadable("journal_corrupt");
    }

    #[test]
    fn a_checkpoint_written_by_a_newer_program_requires_an_upgrade() {
        let data = ScratchDir::new("motor-doctor-newer");
        let store = data.join(STORE);
        fs::create_dir_all(&store).unwrap();
        write_checkpoint(&store, FORMAT_VERSION + 1);
        let findings = check(&data, |_| Ok(MIN_FREE_BYTES)).unwrap();
        let [finding]: [Finding; 1] = findings.try_into().unwrap();
        assert_finding(
            &finding,
            "store.newer_than_program",
            Severity::Error,
            "Remote Builds' job store was written by a newer build, so this build won't start on it. \
             Run `ck upgrade` to install the newest release.",
        );
    }
}
