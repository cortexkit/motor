use crate::storage::{verify_store, StoreIssue, FORMAT_VERSION};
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

fn check(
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
            Severity::Info,
            "Remote Builds hasn't started on this computer yet, so there's nothing to check.",
            [],
        ))
    } else {
        verify_store(resolved.as_deref().ok_or(CheckError)?)
            .map_err(|_| CheckError)?
            .map(|issue| match issue {
                StoreIssue::CheckpointNotJson => unreadable(&store, "checkpoint_not_json"),
                StoreIssue::JournalCorrupt => unreadable(&store, "journal_corrupt"),
                StoreIssue::NewerFormat(version) => finding(
                    "store.newer_than_program",
                    Severity::Error,
                    "Remote Builds' job store was written by a newer build, so this build won't start on it. Run `ck upgrade` to install the newest release.",
                    [
                        ("store_format", EvidenceValue::Count(version.into())),
                        ("program_format", EvidenceValue::Count(FORMAT_VERSION.into())),
                    ],
                ),
            })
    };

    let free_bytes = available_space(volume_dir).map_err(|_| CheckError)?;
    let disk_finding = (free_bytes < MIN_FREE_BYTES).then(|| {
        finding(
            "disk.low_space",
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

fn unreadable(store: &Path, reason: &str) -> Result<Finding, DecodeError> {
    finding(
        "store.unreadable",
        Severity::Error,
        "Remote Builds can't open its job store, so it won't start; send a doctor report so it can be recovered without losing running jobs.",
        [("store", store_path(store)), ("reason", EvidenceValue::Code(reason.into()))],
    )
}

fn store_path(store: &Path) -> EvidenceValue {
    EvidenceValue::Path {
        category: PathCategory::Data,
        path: store.to_string_lossy().into_owned(),
    }
}

fn finding(
    id: &str,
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
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_doctor::CheckOutput;
    use cortexkit_test_support::ScratchDir;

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
        assert_eq!(
            findings
                .iter()
                .map(|finding| finding.id().as_str())
                .collect::<Vec<_>>(),
            ["store.missing", "disk.low_space"]
        );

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
        assert_eq!(warning.id().as_str(), "disk.low_space");
        assert_eq!(warning.severity(), Severity::Warning);
        assert_eq!(
            warning.evidence()[0].value(),
            &store_path(&data.join(STORE))
        );
        assert_eq!(warning.evidence()[1].value(), &EvidenceValue::Bytes(123));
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
}
