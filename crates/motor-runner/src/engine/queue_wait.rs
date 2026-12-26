use super::*;
use std::cell::RefCell;

pub(super) fn expired(job: &Job, now: u64, setup_wait: u64) -> bool {
    job.state == JobState::Queued
        && job.queued_ms.is_some()
        && job.request.as_ref().is_some_and(|request| {
            job.queue_wait_ms(now).saturating_add(setup_wait)
                >= request.queue_wait_limit_s.saturating_mul(1000)
        })
}

/// Whether dispatch should refuse `id` instead of starting it: its queue wait
/// has reached its limit while it waited behind other work, or for finished
/// jobs' returned files to free their storage budget. A job that can
/// start the first time it is considered still starts, even with a zero
/// budget and while unrelated jobs run: it never waited, so there is no late
/// turn to refuse. The evidence that it was held back is that an earlier
/// dispatch pass left it queued. That is remembered in memory only, so after a
/// runner restart the caller's own withdrawal is what ends an expired job, as
/// before this check existed.
pub(super) fn turn_came_too_late(inner: &Inner, id: Uuid, now: u64) -> bool {
    expired(&inner.jobs[&id], now, 0) && inner.queue_wait_history.held_back.borrow().contains(&id)
}

/// The reply to a withdrawal that found nothing left to withdraw. Dispatch can
/// refuse a job for queue wait while the caller's own withdrawal is on its way,
/// and an earlier withdrawal may have refused it already. Either way the job
/// was withdrawn, so say so, matching its terminal record; anything else has
/// started or ended for another reason.
pub(super) fn settled_withdraw_reply(job: Option<&Job>) -> WithdrawOutcome {
    let refused_for_queue_wait =
        job.and_then(|job| job.terminal.as_ref())
            .is_some_and(|terminal| {
                terminal.outcome
                    == Outcome::RefusedBeforeStart {
                        reason: RefusalReason::QueueWaitExceeded,
                    }
            });
    if refused_for_queue_wait {
        WithdrawOutcome::Withdrawn
    } else {
        WithdrawOutcome::Started
    }
}

#[derive(Default)]
pub(super) struct QueueWaitHistory {
    /// What each queued job was last seen waiting on. For diagnostics: a job
    /// gets an entry as soon as any other job runs, even if both fit.
    last: RefCell<BTreeMap<Uuid, QueueWaitDetail>>,
    /// The jobs that a dispatch pass considered and left waiting.
    held_back: RefCell<BTreeSet<Uuid>>,
    vm_start: RefCell<BTreeMap<Uuid, String>>,
}

// The holders, reservations and queue order are shared by all jobs observed
// in one pass. Store each job's prefix length instead of copying its heads.
struct QueueWaitView {
    seen_ms: u64,
    held_permits: u32,
    holders: String,
    reservations: String,
    heads: Vec<String>,
}

struct QueueWaitDetail {
    view: Arc<QueueWaitView>,
    heads_ahead: usize,
    phase: String,
    annotations: String,
}

impl QueueWaitView {
    fn new(inner: &Inner, index: &DispatchIndex, heads: &[Uuid], now: u64) -> Self {
        let holders: Vec<_> = index
            .holder_ids
            .iter()
            .map(|id| {
                let job = &inner.jobs[id];
                let key = paths::job_key(job);
                let phase = if inner.starting.contains(id) {
                    "setup"
                } else {
                    "running"
                };
                let since_ms = job
                    .started_ms
                    .or_else(|| inner.reserved.get(key).map(|r| r.since_ms))
                    .unwrap_or(job.accepted_ms);
                format!(
                    "job={id} workspace={key} permits={} phase={phase} since_ms={since_ms}",
                    job.weight
                )
            })
            .collect();
        let reservations: Vec<_> = inner
            .reserved
            .iter()
            .map(|(key, r)| format!("workspace={key} since_ms={}", r.since_ms))
            .collect();
        let heads = heads
            .iter()
            .map(|id| {
                let job = &inner.jobs[id];
                format!(
                    "job={id} permits={} accepted_ms={}",
                    job.weight, job.accepted_ms
                )
            })
            .collect();
        Self {
            seen_ms: now,
            held_permits: index.weight,
            holders: holders.join("; "),
            reservations: reservations.join("; "),
            heads,
        }
    }
}

impl QueueWaitDetail {
    fn render(&self, job: &Job, max_weight: u32, last_seen: bool) -> String {
        // Keep the timestamp ahead of the lists, which can be truncated when
        // the detail is prepared for the caller.
        let seen = if last_seen {
            format!("; last_seen_ms={}", self.view.seen_ms)
        } else {
            String::new()
        };
        format!(
            "waiting_on={}{seen}{}; requested_permits={}; held_permits={}/{}; accepted_ms={}; holders=[{}]; reservations=[{}]; heads_ahead=[{}]",
            self.phase,
            self.annotations,
            job.weight,
            self.view.held_permits,
            max_weight,
            job.accepted_ms,
            self.view.holders,
            self.view.reservations,
            self.view.heads[..self.heads_ahead].join("; "),
        )
    }
}

impl Runner {
    #[cfg(any(windows, test))]
    pub(super) fn job_vm_start_blocked(
        &self,
        inner: &Inner,
        index: &DispatchIndex,
        id: Uuid,
        now: u64,
    ) -> bool {
        let history = &inner.queue_wait_history;
        let Some(reason) = crate::windows::vm_start_wait(&self.core.config) else {
            history.vm_start.borrow_mut().remove(&id);
            return false;
        };
        history.vm_start.borrow_mut().insert(id, reason.clone());
        Self::remember_deferral(inner, index, id, now, reason);
        true
    }

    /// Remember that dispatch reached `id` and left it waiting for room in the
    /// budget for returned files. Finished jobs hold that budget too, until
    /// their files expire, so the job can wait with nothing running or being
    /// set up, where `remember_queue_wait` records nothing for the first head.
    pub(super) fn remember_return_budget_wait(
        &self,
        inner: &Inner,
        index: &DispatchIndex,
        id: Uuid,
        now: u64,
    ) {
        let (phase, _) = self.queue_wait_label_with(inner, index, id, now, || None);
        Self::remember_deferral(inner, index, id, now, phase);
    }

    fn remember_deferral(inner: &Inner, index: &DispatchIndex, id: Uuid, now: u64, phase: String) {
        let heads = index.heads(inner, now);
        let detail = QueueWaitDetail {
            view: Arc::new(QueueWaitView::new(inner, index, &heads, now)),
            heads_ahead: scheduling::heads_ahead(inner, &heads, &inner.jobs[&id], now),
            phase,
            annotations: String::new(),
        };
        let history = &inner.queue_wait_history;
        history.held_back.borrow_mut().insert(id);
        history.last.borrow_mut().insert(id, detail);
    }

    pub(super) fn queue_wait_label_with(
        &self,
        inner: &Inner,
        index: &DispatchIndex,
        id: Uuid,
        now: u64,
        blocking_head: impl FnOnce() -> Option<(Uuid, bool)>,
    ) -> (String, Option<(Uuid, bool)>) {
        let phase = self
            .queue_wait_phase_at(inner, index, id, now)
            .unwrap_or(QUEUE_ORDER_WAIT);
        if phase != QUEUE_ORDER_WAIT {
            let reason = if phase == "returned bytes budget" {
                let needs = self.return_budget_charge(&inner.jobs[&id]).unwrap_or(0);
                let reserved = inner.jobs.values().fold(0u64, |sum, job| {
                    sum.saturating_add(job.return_reserved_bytes)
                });
                let budget = self.core.config.return_budget_bytes.unwrap_or(0);
                format!("{phase} (needs {needs} bytes; {reserved} of {budget} bytes reserved)")
            } else {
                phase.to_owned()
            };
            return (reason, None);
        }
        let blocking = blocking_head();
        let label = match blocking {
            Some((_, true)) => "gate job ahead",
            Some((_, false)) => "older job ahead needs more free permits",
            None => {
                if let Some(reason) = inner.queue_wait_history.vm_start.borrow().get(&id) {
                    return (reason.clone(), None);
                }
                QUEUE_ORDER_WAIT
            }
        };
        (label.to_owned(), blocking)
    }

    pub(super) fn dispatch_pending<'a>(
        &'a self,
        mut inner: crate::state_lock::StateGuard<'a, Inner>,
        mut now: u64,
    ) -> io::Result<()> {
        while let Some(id) = self.dispatch(&mut inner, now)? {
            // Withdrawal takes the job log before the state lock and saves
            // with the state lock released. Rebuild the index afterwards:
            // other jobs may have queued or finished during the save.
            drop(inner);
            self.withdraw_for(id, None, false)?;
            inner = self.core.inner.lock().unwrap();
            now = self.now();
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn queue_wait_detail(&self, inner: &Inner, id: Uuid) -> String {
        self.queue_wait_detail_with_index(inner, &DispatchIndex::build(inner), id)
    }

    pub(super) fn queue_wait_detail_with_index(
        &self,
        inner: &Inner,
        index: &DispatchIndex,
        id: Uuid,
    ) -> String {
        let Some(job) = inner.jobs.get(&id) else {
            return "unknown job".into();
        };
        let now = self.now();
        let heads = index.heads(inner, now);
        let heads_ahead = scheduling::heads_ahead(inner, &heads, job, now);
        let has_blockers = heads_ahead > 0
            || index.holder_ids.iter().any(|holder| *holder != id)
            || inner
                .reserved
                .keys()
                .any(|key| !inner.starting.contains(&id) || key != paths::job_key(job));
        let max_weight = self.core.config.max_weight;
        if !has_blockers {
            // A holder can finish before we write the refusal. A Windows boot
            // can also be the only live reservation, which doesn't explain
            // what held the refused job before it got the slot.
            if let Some(last) = inner.queue_wait_history.last.borrow().get(&id) {
                return last.render(job, max_weight, true);
            }
        }
        let (phase, annotations) = self.queue_wait_reason(inner, index, id, now, || {
            self.blocking_head(inner, &heads, id, index.weight, now)
        });
        QueueWaitDetail {
            view: Arc::new(QueueWaitView::new(inner, index, &heads, now)),
            heads_ahead,
            phase,
            annotations,
        }
        .render(job, max_weight, false)
    }

    fn queue_wait_reason(
        &self,
        inner: &Inner,
        index: &DispatchIndex,
        id: Uuid,
        now: u64,
        blocking_head: impl FnOnce() -> Option<(Uuid, bool)>,
    ) -> (String, String) {
        let (phase, blocking) = self.queue_wait_label_with(inner, index, id, now, blocking_head);
        let annotations = if let Some((head, _)) = blocking {
            format!(
                "; blocked_by=job={head} permits={}",
                inner.jobs[&head].weight
            )
        } else if phase == SIBLING_USER_WAIT {
            // The holders list alone doesn't say which other jobs use this checkout.
            let users: Vec<_> = index
                .checkout_sibling_users(crate::caller_path::job_key(&inner.jobs[&id]))
                .into_iter()
                .map(|(user, weight)| {
                    let key = inner
                        .jobs
                        .get(&user)
                        .map_or("unknown", |j| paths::job_key(j));
                    format!("job={user} workspace={key} permits={weight}")
                })
                .collect();
            format!("; sibling_users=[{}]", users.join("; "))
        } else {
            String::new()
        };
        (phase, annotations)
    }

    /// Remember the queued jobs that a finished dispatch pass left waiting
    /// behind other work. A job that waits only for its own earlier start
    /// attempt, or whose withdrawal is being saved, is not behind other work.
    pub(super) fn remember_held_back(inner: &Inner, index: &DispatchIndex, now: u64) {
        let last = inner.queue_wait_history.last.borrow();
        let mut held_back = inner.queue_wait_history.held_back.borrow_mut();
        held_back.retain(|id| last.contains_key(id));
        held_back.extend(index.queued.values().flatten().copied().filter(|id| {
            last.contains_key(id)
                && !inner.terminal_saves.contains(id)
                && !Self::start_deferred(inner, *id, now)
        }));
    }

    pub(super) fn remember_queue_wait(
        &self,
        inner: &Inner,
        index: &DispatchIndex,
        now: u64,
        heads: &[Uuid],
        blockers: &BTreeMap<Uuid, Option<(Uuid, bool)>>,
        last_blocker: Option<(Uuid, bool)>,
    ) {
        let mut history = inner.queue_wait_history.last.borrow_mut();
        // Keep starting jobs too: a Windows job may still be withdrawn during setup.
        history.retain(|id, _| {
            inner
                .jobs
                .get(id)
                .is_some_and(|job| job.state == JobState::Queued && job.terminal.is_none())
        });
        inner
            .queue_wait_history
            .vm_start
            .borrow_mut()
            .retain(|id, _| history.contains_key(id));
        let positions: BTreeMap<_, _> = heads.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let mut view = None;
        for id in index.queued.values().flatten().copied() {
            let heads_ahead = positions
                .get(&id)
                .copied()
                .or_else(|| scheduling::priority_heads_ahead(inner, heads, &inner.jobs[&id], now))
                .unwrap_or(heads.len());
            if heads_ahead == 0 && index.holder_ids.is_empty() && inner.reserved.is_empty() {
                continue;
            }
            let (phase, annotations) = self.queue_wait_reason(inner, index, id, now, || {
                heads
                    .get(heads_ahead)
                    .and_then(|head| blockers.get(head).copied())
                    .unwrap_or(last_blocker)
            });
            let view =
                view.get_or_insert_with(|| Arc::new(QueueWaitView::new(inner, index, heads, now)));
            history.insert(
                id,
                QueueWaitDetail {
                    view: view.clone(),
                    heads_ahead,
                    phase,
                    annotations,
                },
            );
        }
    }
}
