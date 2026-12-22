//! The files that record a pipeline inside the Windows job VM.
//!
//! They lie outside the job's profile, in a folder only SYSTEM and
//! administrators may change. The job account may read the recorder and may
//! overwrite the record's contents, but cannot replace either file.

use crate::source_seal::native::{open, set_descriptor, sid_text};
use std::{io, path::Path};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, HANDLE},
    Storage::FileSystem::{READ_CONTROL, WRITE_DAC},
};

pub struct Recording(());

fn restrict(path: &Path, directory: bool, sid: &str, rights: &str) -> io::Result<()> {
    let inherited = if directory { "OICI" } else { "" };
    // `D:P` protects the access list: permissions that ProgramData would pass on
    // to new files, such as other accounts' right to create them, do not apply.
    let policy = format!(
        "D:P(A;{inherited};FA;;;SY)(A;{inherited};FA;;;BA)(A;{inherited};{rights};;;{sid})"
    );
    set_descriptor(
        &open(path, directory, READ_CONTROL | WRITE_DAC)?,
        &policy,
        false,
    )
}

impl Recording {
    /// Create the folder, recorder and blank record. `token` is the job's token
    /// and only names its account. Runs before any process of the command; an
    /// existing folder is refused, since the agent did not make it.
    pub fn create(token: HANDLE) -> io::Result<Self> {
        Self::create_in(Path::new(super::WINDOWS_DIRECTORY), &sid_text(token)?)
    }

    fn create_in(directory: &Path, sid: &str) -> io::Result<Self> {
        const READ: &str = "0x001200a9"; // FILE_GENERIC_READ | FILE_GENERIC_EXECUTE
        const READ_WRITE: &str = "0x0012019f"; // FILE_GENERIC_READ | FILE_GENERIC_WRITE
        let record = directory.join(super::RECORD_FILE);
        let recorder = directory.join(super::RECORDER_FILE);
        // Bash accepts C:/ paths, but not backslashes inside its quotes.
        let text = super::recorder(&record.to_string_lossy().replace('\\', "/"))
            .ok_or_else(|| io::Error::other("pipeline record path needs quoting"))?;
        std::fs::create_dir(directory)?;
        restrict(directory, true, sid, READ)?;
        std::fs::write(&recorder, text)?;
        restrict(&recorder, false, sid, READ)?;
        std::fs::write(&record, super::blank())?;
        restrict(&record, false, sid, READ_WRITE)?;
        Ok(Self(()))
    }

    /// Read the record once no process of the command remains.
    pub fn finish(self) -> io::Result<Option<Vec<i32>>> {
        let record = Path::new(super::WINDOWS_DIRECTORY).join(super::RECORD_FILE);
        super::read(open(&record, false, GENERIC_READ)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::{
        Security::TOKEN_QUERY,
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    /// Runs as the account that also creates the files, so it checks the rights
    /// this account is granted. That the job account cannot replace the files
    /// needs the agent service and is checked in a real job VM.
    #[test]
    fn the_files_are_created_once_and_the_record_can_be_overwritten() {
        let directory = cortexkit_test_support::scratch_root()
            .join(format!("pipestatus-{}", std::process::id()));
        std::fs::create_dir_all(directory.parent().unwrap()).unwrap();
        let mut token = std::ptr::null_mut();
        assert_ne!(
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) },
            0
        );
        let token = unsafe { std::fs::File::from_raw_handle(token) };
        let sid = sid_text(token.as_raw_handle()).unwrap();
        Recording::create_in(&directory, &sid).unwrap();
        assert!(Recording::create_in(&directory, &sid).is_err());
        let record = directory.join(crate::pipestatus::RECORD_FILE);
        let read = || crate::pipestatus::read(open(&record, false, GENERIC_READ).unwrap()).unwrap();
        assert_eq!(read(), None);
        std::io::Write::write_all(
            &mut std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&record)
                .unwrap(),
            b"1 0\n",
        )
        .unwrap();
        assert_eq!(read(), Some(vec![1, 0]));
        set_descriptor(
            &open(&directory, true, READ_CONTROL | WRITE_DAC).unwrap(),
            &format!("D:P(A;OICI;FA;;;{sid})"),
            false,
        )
        .unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
