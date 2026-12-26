//! What asks this program to stop: SIGINT and SIGTERM on Unix; Ctrl-C and
//! Ctrl-Break on Windows, and for the service also a closed console window.
use std::io;

/// Listening replaces the system's default, which would end the program at once.
pub struct StopSignals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    /// `None` for a command in somebody's terminal. Without a listener Windows ends
    /// the program when its window is closed, as a hang-up does on Unix.
    #[cfg(windows)]
    close: Option<tokio::signal::windows::CtrlClose>,
}

impl StopSignals {
    /// For a command that follows a job. Closing its window only detaches it, and
    /// the job goes on. Ctrl-C is what cancels the job.
    pub(crate) fn listen_in_terminal() -> io::Result<Self> {
        Self::listen_without_close()
    }

    /// For the service, which has to stop in order also when its window is closed.
    pub fn listen() -> io::Result<Self> {
        #[allow(unused_mut)]
        let mut signals = Self::listen_without_close()?;
        #[cfg(windows)]
        {
            signals.close = Some(tokio::signal::windows::ctrl_close()?);
        }
        Ok(signals)
    }

    #[cfg(unix)]
    fn listen_without_close() -> io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    #[cfg(windows)]
    fn listen_without_close() -> io::Result<Self> {
        use tokio::signal::windows;
        Ok(Self {
            ctrl_c: windows::ctrl_c()?,
            ctrl_break: windows::ctrl_break()?,
            close: None,
        })
    }

    /// Waits for the next signal. `None` means that no more can arrive.
    ///
    /// After its console window was closed, Windows ends the program about five
    /// seconds later, whatever it is doing.
    pub async fn recv(&mut self) -> Option<()> {
        #[cfg(unix)]
        tokio::select! {
            Some(()) = self.interrupt.recv() => Some(()),
            Some(()) = self.terminate.recv() => Some(()),
            else => None,
        }
        #[cfg(windows)]
        let closed = async {
            match &mut self.close {
                Some(close) => close.recv().await,
                None => std::future::pending().await,
            }
        };
        #[cfg(windows)]
        tokio::select! {
            Some(()) = self.ctrl_c.recv() => Some(()),
            Some(()) = self.ctrl_break.recv() => Some(()),
            Some(()) = closed => Some(()),
            else => None,
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{os::windows::process::CommandExt, time::Duration};
    use windows_sys::Win32::System::{
        Console::{
            GenerateConsoleCtrlEvent, SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT,
        },
        Threading::CREATE_NO_WINDOW,
    };

    #[tokio::test]
    async fn closing_the_window_stops_the_service_and_not_the_job_of_a_command() {
        assert!(StopSignals::listen().unwrap().close.is_some());
        assert!(StopSignals::listen_in_terminal().unwrap().close.is_none());
    }

    #[test]
    fn ctrl_c_and_ctrl_break_are_signals_to_stop() {
        const CHILD: &str = "MOTOR_TEST_STOP_SIGNALS";
        if std::env::var_os(CHILD).is_none() {
            // The events reach every program of a console, so the test needs one
            // of its own, which this flag gives it.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "stop_signals::tests::ctrl_c_and_ctrl_break_are_signals_to_stop",
                ])
                .env(CHILD, "1")
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // A program inherits from its parent whether it ignores Ctrl-C.
        // SAFETY: without a handler, the call only clears that mark.
        assert_ne!(unsafe { SetConsoleCtrlHandler(None, 0) }, 0);
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut signals = StopSignals::listen().unwrap();
                for event in [CTRL_C_EVENT, CTRL_BREAK_EVENT] {
                    // SAFETY: the call takes only numbers. Group 0 is every
                    // program of this console, which is only this one.
                    assert_ne!(unsafe { GenerateConsoleCtrlEvent(event, 0) }, 0);
                    let signal = tokio::time::timeout(Duration::from_secs(10), signals.recv());
                    assert_eq!(signal.await, Ok(Some(())));
                }
            });
    }
}
