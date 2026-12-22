//! Makes a job's unit record the exit code of each part of its pipeline.
use super::*;

/// The unit shell's start of the caller's command.
pub(super) const RUN_COMMAND: &str = "/bin/bash -c \"$1\"";

/// Give the recorder to the shell that runs the caller's command, and to no
/// other: `BASH_ENV` in the unit's environment would also reach the unit shell
/// around it and every script the job starts.
pub(super) fn with_recorder(shell: &str) -> String {
    shell.replacen(
        RUN_COMMAND,
        &format!(
            "BASH_ENV=/motor-tools/{} {RUN_COMMAND}",
            pipestatus::RECORDER_FILE
        ),
        1,
    )
}

impl Sandbox {
    /// Record the exit code of each part of the command's pipeline. The recorder
    /// lies in the read-only tool mount, so the job cannot replace it. The report
    /// is optional: if it cannot be prepared, the job runs without it.
    pub(crate) fn recording_pipestatus(mut self) -> Self {
        match self.prepare_pipestatus() {
            Ok(()) => self.pipestatus = true,
            Err(error) => {
                tracing::warn!(job_id = %self.id, %error, "pipeline exit codes will not be recorded")
            }
        }
        self
    }
    fn prepare_pipestatus(&mut self) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let recorder = pipestatus::recorder(&format!("/motor-output/{}", pipestatus::RECORD_FILE))
            .ok_or_else(|| io::Error::other("pipeline record path needs quoting"))?;
        // As for the exit file: allocate and flush the block before job code
        // can fill the volume. The recorder overwrites it without truncation.
        let record = self.runtime.0.join("output").join(pipestatus::RECORD_FILE);
        fs::write(&record, pipestatus::blank())?;
        File::open(&record)?.sync_all()?;
        let tools = self.runtime.0.join("tools");
        fs::create_dir_all(&tools)?;
        fs::set_permissions(&tools, fs::Permissions::from_mode(0o755))?;
        let file = tools.join(pipestatus::RECORDER_FILE);
        fs::write(&file, recorder)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        let mount = bind(&tools, Path::new("/motor-tools"))?;
        if !self.read_only.contains(&mount) {
            self.read_only.push(mount);
        }
        Ok(())
    }
}
