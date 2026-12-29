use std::sync::{Condvar, Mutex};

use super::{check, Control, Problem};

pub(in crate::go_modules) const MAX_DOWNLOADED: u64 = 512 * 1024 * 1024;

/// A read reserves its buffer before blocking and returns unused credit. Never
/// hold the shared lock while waiting for the network.
pub(in crate::go_modules) struct Budget {
    state: Mutex<State>,
    available: Condvar,
}

struct State {
    left: u64,
    reserved: u64,
    streak: u8,
    halt: Option<Problem>,
}

impl Budget {
    pub(in crate::go_modules) fn new(bytes: u64) -> Self {
        Self {
            state: Mutex::new(State {
                left: bytes,
                reserved: 0,
                streak: 0,
                halt: None,
            }),
            available: Condvar::new(),
        }
    }

    pub(in crate::go_modules) fn cutoff(&self) -> Option<Problem> {
        self.state.lock().unwrap().halt
    }

    pub(super) fn check_start(&self) -> Result<(), Problem> {
        let mut state = self.state.lock().unwrap();
        if state.left == 0 && state.reserved == 0 {
            state.halt.get_or_insert(Problem::DownloadLimit);
        }
        state.halt.map_or(Ok(()), Err)
    }

    pub(in crate::go_modules) fn halt(&self, problem: Problem) {
        self.state.lock().unwrap().halt.get_or_insert(problem);
        self.available.notify_all();
    }

    pub(super) fn finish_transfer(&self, result: Result<(), Problem>) {
        let mut state = self.state.lock().unwrap();
        match result {
            Err(Problem::Transport) => {
                state.streak = state.streak.saturating_add(1);
                if state.streak >= 3 {
                    state.halt.get_or_insert(Problem::TransportCutoff);
                }
            }
            Err(Problem::StepLimit) => {
                state.halt.get_or_insert(Problem::StepLimit);
            }
            Ok(()) | Err(Problem::Status | Problem::Redirect | Problem::FileLimit) => {
                state.streak = 0
            }
            _ => {}
        }
        if state.halt.is_some() {
            self.available.notify_all();
        }
    }

    pub(super) fn read(
        &self,
        control: &Control<'_>,
        buffer: &mut [u8],
        read: impl FnOnce(&mut [u8]) -> Result<usize, Problem>,
    ) -> Result<usize, Problem> {
        let mut state = self.state.lock().unwrap();
        let len = loop {
            let remaining = check(control)?;
            if let Some(reason) = state.halt {
                return Err(reason);
            }
            if state.left > 0 {
                break state.left.min(buffer.len() as u64);
            }
            if state.reserved == 0 {
                // A sole one-byte probe distinguishes an exact fit from an
                // oversized response. The extra byte is never written.
                break 0;
            }
            state = self
                .available
                .wait_timeout(state, remaining.min(super::MAX_WAIT))
                .unwrap()
                .0;
        };
        let reserved = len.max(1);
        state.left -= len;
        state.reserved += reserved;
        drop(state);

        let result = read(&mut buffer[..reserved as usize]);
        let mut state = self.state.lock().unwrap();
        state.reserved -= reserved;
        let count = result.unwrap_or_default() as u64;
        state.left += len.saturating_sub(count);
        if count > len {
            state.halt.get_or_insert(Problem::DownloadLimit);
            self.available.notify_all();
            return Err(Problem::DownloadLimit);
        }
        self.available.notify_all();
        result
    }
}
