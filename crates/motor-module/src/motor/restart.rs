use super::*;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct ResumeData<R = RunRequest, O = crate::ReturnOptions, C = String> {
    pub request: R,
    pub returns: O,
    pub caller: C,
    pub submitted_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<snapshot::SnapshotCapture>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_sweeps_only_transfer_spools() {
        let dir = cortexkit_test_support::ScratchDir::new("restart-spool-sweep");
        let old_upload = snapshot::Spool::new(&dir, Uuid::now_v7()).unwrap();
        let old_prepare = snapshot::Spool::new(&dir, Uuid::now_v7()).unwrap();
        std::fs::write(old_upload.0.join("bundle-0"), "interrupted upload").unwrap();
        std::fs::create_dir(dir.join("transfer-unrecognized")).unwrap();
        snapshot::Spool::sweep(&dir).unwrap();
        assert!(!old_upload.0.exists());
        assert!(!old_prepare.0.exists());
        assert!(dir.join("transfer-unrecognized").is_dir());
    }
}
