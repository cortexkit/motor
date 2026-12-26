//! What `ck motor run` prints while a job waits: for a server, for its upload
//! and for the preparation of its checkout.
use motor_protocol::{JobStatusReply, Progress, ProgressPhase, Uuid};
use std::io::Write;
use tokio::time::Instant;

pub(super) fn linux_lease_wait(label: &str) -> bool {
    label.starts_with(crate::hosted::LEASE_WAIT_LABEL)
        || label.starts_with(crate::hosted::PROJECT_FIRST_LABEL)
        || label.split("; ").next() == Some(crate::hosted::WORKSPACE_BUSY_LABEL)
}

#[derive(Default)]
pub(super) struct QueueDisplay {
    last: Option<(String, Option<Uuid>)>,
    upload_at: Option<Instant>,
    pub(super) started: bool,
    offer_gate_spill: bool,
    offered_first: bool,
    /// The job's stream says what the preparation of its checkout is doing.
    preparing: bool,
    /// A line about a wait was printed, so the start is worth a line too. A job
    /// that never visibly waited doesn't add one to stderr for scripts to skip.
    announced: bool,
}

impl QueueDisplay {
    pub(super) fn new(offer_gate_spill: bool) -> Self {
        Self {
            offer_gate_spill,
            ..Self::default()
        }
    }

    pub(super) fn started(&mut self, err: &mut dyn Write) {
        if !self.started {
            self.started = true;
            if self.announced {
                let _ = writeln!(err, "ck motor run: started");
            }
        }
    }

    pub(super) fn observe(&mut self, status: &JobStatusReply, err: &mut dyn Write) {
        if status.state == "running" {
            self.started(err);
        }
        // Status can say queued during a moving upload. Trust fresh stream
        // progress, but keep polling so older runners without queue heartbeats
        // still show why a job waits when upload updates stop.
        if self.started
            || status.state != "queued"
            || self
                .upload_at
                .is_some_and(|at| at.elapsed() <= crate::motor::progress::UPDATE_INTERVAL)
        {
            return;
        }
        let Some(waiting) = status.waiting_on.as_deref() else {
            return;
        };
        if self.preparing && waiting == "workspace setup" {
            // The stream already names the step, which says more.
            return;
        }
        // Status repeats the `ck motor first` advice; the terminal shows it once.
        let (waiting, offer) = crate::hosted::split_first_offer(waiting);
        let offer = offer.filter(|_| !self.offered_first);
        let key = (
            waiting.to_owned(),
            status.blocker.as_ref().map(|blocker| blocker.job_id),
        );
        if self.last.as_ref() == Some(&key) && offer.is_none() {
            return;
        }
        self.last = Some(key);
        if [
            crate::hosted::RECONNECTING_LABEL,
            crate::hosted::CUT_UPLOAD_LABEL,
            crate::motor::RESULT_NOT_FETCHED,
        ]
        .contains(&waiting)
        {
            // Not a queue position: ck-motor lost the server connection while
            // the job waited there, and the job keeps its place meanwhile.
            self.announced = true;
            let _ = writeln!(err, "ck motor run: {waiting}");
            return;
        }
        if matches!(
            waiting,
            "permits"
                | "gate job ahead"
                | "cache fill ahead needs more free permits"
                | "older job ahead needs more free permits"
                | "demand exceeds capacity"
        ) {
            return;
        }
        let detail = match &status.blocker {
            Some(blocker) => {
                let activity = match waiting {
                    "workspace owner" if blocker.started_ms.is_some() => {
                        "which is running in this checkout"
                    }
                    "workspace owner" => "which is holding this checkout",
                    "sibling user of this checkout" => "which is using this checkout as a sibling",
                    "sibling checkout owner" => "which is holding a sibling checkout",
                    "checkout disk" => "which is holding this checkout disk",
                    _ => "which is holding the checkout",
                };
                let mut facts = Vec::new();
                if let Some(ms) = blocker.started_ms {
                    let seconds = ms / 1000 % 86400;
                    facts.push(format!(
                        "started {:02}:{:02}:{:02}Z",
                        seconds / 3600,
                        seconds / 60 % 60,
                        seconds % 60
                    ));
                }
                if let Some(seconds) = blocker.timeout_s {
                    let limit = if seconds.is_multiple_of(3600) {
                        format!("{} h", seconds / 3600)
                    } else if seconds.is_multiple_of(60) {
                        format!("{} min", seconds / 60)
                    } else {
                        format!("{seconds} s")
                    };
                    facts.push(format!("limit {limit}"));
                }
                let facts = if facts.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", facts.join(", "))
                };
                format!("job {} {activity}{facts}", blocker.job_id)
            }
            None => waiting.to_owned(),
        };
        self.announced = true;
        let mut detail = detail;
        if self.offer_gate_spill && status.blocker.is_none() && linux_lease_wait(waiting) {
            // A job over the overflow limits needs both the smaller request and
            // the flag, so they form one piece of advice.
            match detail.strip_suffix(" can start sooner") {
                Some(limits) => {
                    detail = format!("{limits} with --allow-spill can start sooner");
                }
                None => detail.push_str("; --allow-spill can start sooner"),
            }
        }
        if let Some(offer) = offer {
            detail.push_str(offer);
            self.offered_first = true;
        }
        if !waiting.starts_with(crate::hosted::PROJECT_FIRST_LABEL) {
            detail.insert_str(0, "waiting for ");
        }
        let _ = writeln!(err, "ck motor run: queued: {detail}");
    }

    pub(super) fn progress(&mut self, progress: &Progress, err: &mut dyn Write) {
        if self.started {
            return;
        }
        match progress.phase() {
            ProgressPhase::Upload => {
                if let Some(detail) = progress.detail() {
                    self.upload_at = Some(Instant::now());
                    self.last = None;
                    self.announced = true;
                    let _ = writeln!(err, "ck motor run: {detail}");
                }
            }
            ProgressPhase::QueueWait => {
                self.upload_at = None;
                self.preparing = false;
                if let Some(detail) = progress.detail() {
                    self.announced = true;
                    let _ = writeln!(err, "ck motor run: {detail}");
                }
            }
            phase if *phase == crate::motor::progress::prepare_phase() => {
                self.upload_at = None;
                self.preparing = true;
                self.announced = true;
                let step = progress
                    .detail()
                    .map(|step| format!(": {step}"))
                    .unwrap_or_default();
                let _ = writeln!(err, "ck motor run: preparing the checkout{step}");
            }
            _ => {}
        }
    }
}
