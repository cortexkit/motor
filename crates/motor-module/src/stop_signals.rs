//! What asks this program to stop: SIGINT and SIGTERM on Unix; Ctrl-C,
//! Ctrl-Break and closing the console window on Windows.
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
    #[cfg(windows)]
    close: tokio::signal::windows::CtrlClose,
}

impl StopSignals {
    #[cfg(unix)]
    pub fn listen() -> io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    #[cfg(windows)]
    pub fn listen() -> io::Result<Self> {
        use tokio::signal::windows;
        Ok(Self {
            ctrl_c: windows::ctrl_c()?,
            ctrl_break: windows::ctrl_break()?,
            close: windows::ctrl_close()?,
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
        tokio::select! {
            Some(()) = self.ctrl_c.recv() => Some(()),
            Some(()) = self.ctrl_break.recv() => Some(()),
            Some(()) = self.close.recv() => Some(()),
            else => None,
        }
    }
}
