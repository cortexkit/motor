//! How ck-motor starts other programs: without a console window on Windows, Git
//! at a low priority, and as a group that ends as a whole when it hangs.
use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus},
};

/// A command for `program`. ck-motor runs in the background, and on Windows a
/// console program started from there would open a window for a moment.
pub(crate) fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    command
}

/// The folders where this process looks for programs.
pub(crate) fn search_path() -> Vec<PathBuf> {
    absolute_folders(&std::env::var_os("PATH").unwrap_or_default())
}

/// A relative folder on the search path is left out, because it would let the
/// current folder choose the program.
fn absolute_folders(path: &OsStr) -> Vec<PathBuf> {
    std::env::split_paths(path)
        .filter(|folder| folder.is_absolute())
        .collect()
}

/// The folders where Git for Windows puts `git.exe`, for all users and for one.
/// ck-motor keeps the search path from the start of the CortexKit service, so a
/// Git that was installed later isn't on it.
#[cfg(any(windows, test))]
pub(crate) fn windows_git_folders(variable: impl Fn(&str) -> Option<PathBuf>) -> Vec<PathBuf> {
    let everyone = variable("ProgramFiles");
    let one_person = variable("LOCALAPPDATA").map(|folder| folder.join("Programs"));
    everyone
        .into_iter()
        .chain(one_person)
        .map(|folder| folder.join("Git").join("cmd"))
        .collect()
}

/// The Git program, or nothing if this computer has none that ck-motor can find.
pub(crate) fn find_git() -> Option<PathBuf> {
    #[cfg(unix)]
    let (folders, name) = (search_path(), "git");
    #[cfg(windows)]
    let (folders, name) = {
        let mut folders = search_path();
        folders.extend(windows_git_folders(|name| {
            std::env::var_os(name).map(PathBuf::from)
        }));
        (folders, "git.exe")
    };
    find_program(&folders, name)
}

pub(crate) fn find_program(folders: &[PathBuf], name: impl AsRef<Path>) -> Option<PathBuf> {
    folders
        .iter()
        .map(|folder| folder.join(name.as_ref()))
        .find(|program| program.is_file())
}

/// Git at a low priority. Packing a large checkout can use every core for
/// seconds. Many jobs can be submitted at once, and the person's own programs on
/// this computer go first.
pub(crate) fn low_priority_git() -> Command {
    #[cfg(unix)]
    {
        let mut command = command("nice");
        command.args(["-n", "10", "git"]);
        command
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW,
        };
        // Programs that Git starts inherit this priority.
        let mut command = Command::new(find_git().unwrap_or_else(|| "git".into()));
        command.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        command
    }
}

/// Stops Git and its helpers from asking for a password. Nobody would see the
/// question, and Git would wait for the answer.
pub(crate) fn never_ask(command: &mut Command) -> &mut Command {
    // Git runs the program named here instead of asking in the terminal. One
    // that always fails ends the question on Unix. Git for Windows doesn't bring
    // one, but takes an empty name as "nobody to ask"; unlike a missing name, it
    // also turns off a program from the person's Git settings.
    const NOBODY: &str = if cfg!(windows) { "" } else { "/usr/bin/false" };
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_ASKPASS", NOBODY)
        .env("SSH_ASKPASS", NOBODY)
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
}

/// A running Git together with everything it started, such as its SSH and
/// credential helpers: a process group on Unix, a job object on Windows.
pub(crate) struct GitGroup {
    child: Child,
    #[cfg(windows)]
    job: subc_jobobject::JobObject,
}

impl GitGroup {
    /// Starts a command made by [`low_priority_git`].
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let child = command.process_group(0).spawn()?;
            Ok(Self { child })
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use subc_jobobject::{ContainedChild, JobObject, CONTAINMENT_CREATION_FLAGS};
            use windows_sys::Win32::System::Threading::BELOW_NORMAL_PRIORITY_CLASS;
            // Git waits until it is in the job, so that no helper can start
            // outside it. This call replaces the flags set before.
            command.creation_flags(CONTAINMENT_CREATION_FLAGS | BELOW_NORMAL_PRIORITY_CLASS);
            let job = JobObject::new()?;
            let child = command.spawn()?;
            let pid = child.id();
            let ContainedChild { child, job } = ContainedChild::contain(child, job, pid)?;
            Ok(Self { child, job })
        }
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Ends Git and all its helpers, not only Git itself.
    pub(crate) fn kill(mut self) {
        #[cfg(unix)]
        // SAFETY: kill only takes numbers. Git leads the group with its own
        // process ID, which stays taken until the wait below.
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        #[cfg(windows)]
        let _ = self.job.terminate();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    use std::{
        fs,
        process::Stdio,
        time::{Duration, Instant},
    };

    #[test]
    fn programs_are_looked_for_in_absolute_folders_only() {
        let scratch = ScratchDir::new("motor-find-program");
        let folder = scratch.join("bin");
        let path = std::env::join_paths([Path::new("bin"), &scratch, &folder]).unwrap();
        let folders = absolute_folders(&path);
        assert_eq!(folders, [scratch.to_path_buf(), folder.clone()]);
        assert_eq!(find_program(&folders, "tool"), None);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("tool"), "").unwrap();
        assert_eq!(find_program(&folders, "tool"), Some(folder.join("tool")));
    }

    #[test]
    fn git_for_windows_is_looked_for_where_its_setup_puts_it() {
        let folders = windows_git_folders(|name| Some(Path::new("/base").join(name)));
        assert_eq!(
            folders,
            [
                Path::new("/base/ProgramFiles/Git/cmd"),
                Path::new("/base/LOCALAPPDATA/Programs/Git/cmd"),
            ]
        );
        assert!(windows_git_folders(|_| None).is_empty());
    }

    #[test]
    fn git_asks_nobody_for_a_password() {
        let scratch = ScratchDir::new("motor-never-ask");
        let asked = scratch.join("asked").to_str().unwrap().replace('\\', "/");
        let program = scratch.join("askpass");
        fs::write(
            &program,
            format!("#!/bin/sh\ntouch '{asked}'\necho answer\n"),
        )
        .unwrap();
        #[cfg(unix)]
        fs::set_permissions(
            &program,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        // A program from the person's own settings must not be started either.
        let program = program.to_str().unwrap().replace('\\', "/");
        let fill = |quiet: bool| {
            let mut command = low_priority_git();
            command
                .current_dir(&*scratch)
                .args(["-c", "credential.helper=", "-c"])
                .arg(format!("core.askPass={program}"))
                .args(["credential", "fill"])
                .env_remove("GIT_ASKPASS")
                .env_remove("SSH_ASKPASS")
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if quiet {
                never_ask(&mut command);
            }
            let mut child = command.spawn().unwrap();
            io::Write::write_all(
                &mut child.stdin.take().unwrap(),
                b"protocol=https\nhost=example.invalid\n\n",
            )
            .unwrap();
            child.wait_with_output().unwrap()
        };
        let output = fill(true);
        assert!(!output.status.success(), "{output:?}");
        assert!(!scratch.join("asked").exists(), "{output:?}");
        // The program does get the question otherwise.
        let output = fill(false);
        assert!(output.status.success(), "{output:?}");
        assert!(scratch.join("asked").exists());
    }

    #[test]
    fn a_stopped_git_takes_its_helpers_along() {
        let scratch = ScratchDir::new("motor-git-group");
        let started = scratch.join("started");
        let survived = scratch.join("survived");
        let shell = |path: &std::path::Path| path.to_str().unwrap().replace('\\', "/");
        let mut command = low_priority_git();
        command
            .arg("-c")
            .arg(format!(
                "alias.hang=!(sleep 3; touch '{}') & touch '{}'; wait",
                shell(&survived),
                shell(&started)
            ))
            .arg("hang")
            .current_dir(&*scratch)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut group = GitGroup::spawn(&mut command).unwrap();
        let begun = Instant::now();
        while !started.exists() {
            assert!(begun.elapsed() < Duration::from_secs(20));
            assert!(group.try_wait().unwrap().is_none());
            std::thread::sleep(Duration::from_millis(20));
        }
        group.kill();
        std::thread::sleep(Duration::from_secs(4));
        assert!(!survived.exists(), "a helper outlived Git");
    }
}
