use super::*;
use crate::storage::{history::Pending, now_ms};

impl Motor {
    #[cfg(test)]
    pub(crate) fn refuse_before_start(
        &self,
        reason: RefusalReason,
        detail: Option<String>,
    ) -> io::Result<JobStream> {
        self.refuse_authorized(reason, detail, None, Pending::caller("direct", now_ms()))
    }

    pub(crate) fn refuse_agent(
        &self,
        reason: RefusalReason,
        detail: Option<String>,
        request: &RunRequest,
        caller: &str,
    ) -> io::Result<JobStream> {
        self.refuse_authorized(
            reason,
            detail,
            None,
            Pending::new(request, caller, now_ms()),
        )
    }

    /// A stream whose only record is a before-start refusal under a fresh job
    /// ID. Nothing is snapshotted, uploaded or sent to the runner.
    pub(crate) fn refuse_authorized(
        &self,
        reason: RefusalReason,
        detail: Option<String>,
        secret_hash: Option<[u8; 32]>,
        pending: Pending,
    ) -> io::Result<JobStream> {
        let id = Uuid::now_v7();
        let _admission = self.storage.lease_job(id);
        self.storage.history_pending(id, pending);
        let mut terminal = TerminalRecord::new(id, Outcome::RefusedBeforeStart { reason }, 0, 0, 0)
            .with_ran(Ran::None);
        terminal.refusal_detail = detail.map(bounded_detail);
        self.storage
            .refused_authorized(terminal.clone(), secret_hash)?;
        let (stream, tx, _) = self.stream(id);
        tokio::spawn(async move {
            if let Err(error) = emit(&tx, StreamRecord::Terminal(terminal)).await {
                let _ = tx.send(Err(error)).await;
            }
        });
        Ok(stream)
    }
}
