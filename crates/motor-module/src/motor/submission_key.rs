//! Caller keys share the job's journal record and its submission/attach fence.
use super::{JobStream, Motor};
use crate::{caller_paths::CALLER, storage::JobAttribution};
use motor_protocol::{
    allowed_env, Accepted, AttachRequest, Outcome, Ran, RefusalReason, RunRequest, StreamRecord,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io;
use uuid::Uuid;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeyRecord {
    pub principal: String,
    pub key: String,
    pub digest: String,
    #[serde(default)]
    pub run_sent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<Accepted>,
}

fn digest(request: &RunRequest) -> io::Result<String> {
    let mut caller = request.clone();
    caller.resume_from_seq = None;
    caller = caller.with_progress(false);
    caller.submission_key = None;
    caller.env.retain(|name, _| allowed_env(name));
    let canonical = serde_json_canonicalizer::to_vec(&caller).map_err(io::Error::other)?;
    Ok(format!("{:x}", Sha256::digest(canonical)))
}

impl Motor {
    /// Compare the caller request's digest to the stored digest before
    /// take_return_request translates paths or run_job snapshots the checkout.
    /// keyed_admissions serializes lookup through the durable write of the new
    /// job with its key and the job's insertion into the submissions attach fence.
    pub(crate) async fn submit_agent(
        &self,
        mut request: RunRequest,
        attribution: Option<JobAttribution>,
        principal: &str,
    ) -> io::Result<JobStream> {
        let Some(key) = request.submission_key.clone() else {
            CALLER.settle(&mut request, &mut []);
            let returns = match crate::agent_route::take_return_request(&mut request) {
                Ok(returns) => returns,
                Err(crate::agent_route::ReturnRequestError::InvalidParams(message)) => {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, message))
                }
                Err(crate::agent_route::ReturnRequestError::Rejected(detail)) => {
                    return self.refuse_agent(
                        RefusalReason::RequestRejected,
                        Some(detail.into()),
                        &request,
                        principal,
                    )
                }
            };
            return self.run_agent_recorded(request, attribution, returns, None, principal);
        };
        let cursor = request.resume_from_seq;
        let digest = digest(&request)?;
        let known = {
            let _admission = self.keyed_admissions.lock().unwrap();
            if let Some((id, job)) = self.storage.keyed_job(principal, &key)? {
                if job.submission.as_ref().unwrap().digest != digest {
                    return self.refuse_agent(
                        RefusalReason::RequestRejected,
                        Some("submission_key_mismatch".into()),
                        &request,
                        principal,
                    );
                }
                Some((id, job))
            } else {
                let record = KeyRecord {
                    principal: principal.into(),
                    key,
                    digest,
                    run_sent: false,
                    accepted: None,
                };
                CALLER.settle(&mut request, &mut []);
                let returns = match crate::agent_route::take_return_request(&mut request) {
                    Ok(returns) => returns,
                    Err(crate::agent_route::ReturnRequestError::InvalidParams(message)) => {
                        return Err(io::Error::new(io::ErrorKind::InvalidInput, message))
                    }
                    Err(crate::agent_route::ReturnRequestError::Rejected(detail)) => {
                        let stream = self.refuse_agent(
                            RefusalReason::RequestRejected,
                            Some(detail.into()),
                            &request,
                            principal,
                        )?;
                        self.storage.record_submission(stream.job_id, record)?;
                        return Ok(stream);
                    }
                };
                request.submission_key = None;
                request.resume_from_seq = None;
                return self.run_agent_recorded(
                    request,
                    attribution,
                    returns,
                    Some(record),
                    principal,
                );
            }
        };
        let (id, job) = known.unwrap();
        Self::check_followup_route(Some(&job))?;
        let record = job.submission.unwrap();
        if record.accepted.is_none()
            && job.local_terminal.as_ref().is_some_and(|terminal| {
                matches!(terminal.outcome, Outcome::RefusedBeforeStart { .. })
                    && terminal.ran == Some(Ran::None)
            })
        {
            return self.never_accepted(&request, principal);
        }
        // An entry in submissions means run_job can still send Run or move a
        // spill. After that entry is removed, absent acceptance and unset
        // run_sent markers prove that no runner received the command.
        if self.submission_never_sent(id) {
            return self.never_accepted(&request, principal);
        }
        // The matching digest confirms that the retry requested the same platform.
        self.attach_submission(id, cursor, record.accepted, &request, principal)
            .await
    }

    fn submission_never_sent(&self, id: Uuid) -> bool {
        if self.submissions.lock().unwrap().contains_key(&id) {
            return false;
        }
        // Read after observing the open fence: run_job may have persisted Run
        // and acceptance since keyed_job returned its earlier snapshot.
        self.storage.job(id).is_some_and(|job| {
            job.submission
                .is_some_and(|record| record.accepted.is_none() && !record.run_sent)
                && !job.hosted.is_some_and(|route| route.run_sent())
        })
    }

    fn never_accepted(&self, request: &RunRequest, principal: &str) -> io::Result<JobStream> {
        self.refuse_agent(
            RefusalReason::SubmissionNeverAccepted,
            None,
            request,
            principal,
        )
    }

    async fn attach_submission(
        &self,
        id: Uuid,
        cursor: Option<u64>,
        mut accepted: Option<Accepted>,
        request: &RunRequest,
        principal: &str,
    ) -> io::Result<JobStream> {
        let from = cursor.map_or(0, |seq| seq.saturating_add(1));
        let mut source =
            self.attach_with_progress(AttachRequest::new(id, from), Some(request.progress()))?;
        let mut progress = Vec::new();
        let first = if accepted.is_none() {
            let first = loop {
                let record = source.records.recv().await.transpose()?.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "attach closed before its first result",
                    )
                })?;
                if matches!(record, StreamRecord::Progress(_)) {
                    progress.push(record);
                } else {
                    break record;
                }
            };
            accepted = self
                .storage
                .job(id)
                .and_then(|job| job.submission)
                .and_then(|record| record.accepted);
            if let StreamRecord::Terminal(terminal) = &first {
                if accepted.is_none()
                    && matches!(terminal.outcome, Outcome::RefusedBeforeStart { .. })
                    && terminal.ran == Some(Ran::None)
                {
                    self.storage.local_terminal(terminal.clone())?;
                    return self.never_accepted(request, principal);
                }
            }
            Some(first)
        } else {
            None
        };
        let mut accepted = accepted.unwrap_or_else(|| {
            let mut accepted = Accepted::new(id, 0);
            accepted.platform = request.platform.clone();
            accepted
        });
        accepted.job_id = id;
        // An older client may have saved the host even when the job hides it.
        if self
            .storage
            .job(id)
            .is_some_and(|job| job.hides_hosted_names())
        {
            accepted = accepted.with_placement(cortexkit_exec_remote_types::Placement::new(
                crate::hosted::placement::FIRST_PARTY,
            ));
        }
        self.storage.submission_accepted(id, accepted.clone())?;
        accepted.attached = true;
        let (stream, tx, _) = self.stream(id);
        tokio::spawn(async move {
            if tx.send(Ok(StreamRecord::Accepted(accepted))).await.is_err() {
                return;
            }
            for record in progress {
                if tx.send(Ok(record)).await.is_err() {
                    return;
                }
            }
            if let Some(first) = first {
                if after_cursor(&first, cursor) && tx.send(Ok(first)).await.is_err() {
                    return;
                }
            }
            while let Some(record) = source.records.recv().await {
                if record
                    .as_ref()
                    .is_ok_and(|record| !after_cursor(record, cursor))
                {
                    continue;
                }
                if tx.send(record).await.is_err() {
                    break;
                }
            }
        });
        Ok(stream)
    }

    pub(crate) fn submission_owned(&self, id: Uuid, principal: &str) -> bool {
        self.storage
            .job(id)
            .and_then(|job| job.submission)
            .is_none_or(|record| record.principal == principal)
    }
}

pub(crate) fn after_cursor(record: &StreamRecord, cursor: Option<u64>) -> bool {
    let seq = match record {
        StreamRecord::Started(record) => Some(record.seq),
        StreamRecord::Output(record) => Some(record.seq),
        StreamRecord::ReturnResult(record) => Some(record.seq),
        StreamRecord::ReturnChunk(record) => Some(record.seq),
        StreamRecord::ReturnManifest(record) => Some(record.seq),
        _ => None,
    };
    cursor.is_none_or(|cursor| seq.is_none_or(|seq| seq > cursor))
}
