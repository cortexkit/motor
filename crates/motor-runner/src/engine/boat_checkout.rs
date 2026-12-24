//! Handing a Boat machine's checkout on to the next folder of its repository.
//!
//! A Boat machine runs one job after another for one account. When the next
//! job comes from another folder of the repository the machine built last,
//! admission renames the older folder's checkout to the new folder's place, so
//! the job starts with those build results. Both folders' jobs see the checkout
//! at the same fixed path, so Cargo's records fit the new folder unchanged.
use super::*;
use std::borrow::Cow;

/// How long admission waits for an earlier job's cleanup to let go of a
/// checkout this job could take over. The next job often arrives while that
/// cleanup still relabels the checkout and deletes the job's private files.
/// Not waiting would delete the build results a moment later, in the sweep that
/// frees the machine; a cleanup that hangs must not hold up the job for long.
#[cfg(target_os = "linux")]
const CLEANUP_LIMIT: Duration = Duration::from_secs(30);

/// Whether a job may take over the machine's checkout of its repository.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TakeOver {
    /// There is none, or the job's own folder has a checkout already.
    Nothing,
    Refused(String),
    /// Only the cleanup after an earlier job is in the way.
    CleaningUp(&'static str),
    Ready,
}

/// Remove what a crash in the middle of a move left behind. A leftover only
/// takes up space, so failing to remove it must not keep the machine down.
#[cfg(target_os = "linux")]
pub(super) fn clean_staging(config: &Config) {
    for root in config
        .owned_workspace_roots
        .iter()
        .chain(config.caller_roots.iter().map(|root| &root.host_root))
    {
        if let Err(error) = crate::fork_adoption::clean_staging(root) {
            tracing::warn!(root = %root.display(), %error, "cannot remove an interrupted checkout move");
        }
    }
}

/// The fixed path to record for a checkout that a Boat job was prepared in.
/// `config` is the job's own configuration, which names its account.
pub(super) fn fixed_path(config: &Config, request: &Run) -> Option<String> {
    #[cfg(target_os = "linux")]
    if config.boat_profile {
        return paths::fixed_paths(config, request)
            .ok()
            .flatten()
            .map(|fixed| fixed.checkout.to_string_lossy().into_owned());
    }
    let _ = (config, request);
    None
}

impl Runner {
    /// The configuration to prepare and launch this job with. It differs from
    /// the runner's only in the Boat profile, where the account in the fixed
    /// checkout path is the job's and not the machine's.
    pub(super) fn job_config(&self, id: Uuid) -> Cow<'_, Config> {
        let config = &self.core.config;
        if !config.boat_profile || config.fixed_path_repositories.is_empty() {
            return Cow::Borrowed(config);
        }
        let inner = self.core.inner.lock().unwrap();
        let account_subject = inner
            .jobs
            .get(&id)
            .and_then(|job| job.fixed_path_account.clone());
        drop(inner);
        Cow::Owned(Config {
            account_subject,
            ..config.clone()
        })
    }
}

#[cfg(target_os = "linux")]
impl Runner {
    /// Give the cleanup after an earlier job a moment to finish when nothing
    /// else keeps this job from taking over the machine's checkout.
    pub(super) fn await_boat_checkout(&self, request: &Run, lease: Option<&VerifiedLease>) {
        if self.takes_checkouts_over() && unsafe { libc::geteuid() } == 0 {
            self.await_checkout_cleanup(request, lease, CLEANUP_LIMIT);
        }
    }

    pub(super) fn await_checkout_cleanup(
        &self,
        request: &Run,
        lease: Option<&VerifiedLease>,
        limit: Duration,
    ) {
        const POLL: Duration = Duration::from_millis(50);
        let started = std::time::Instant::now();
        loop {
            let state = self.take_over(&self.core.inner.lock().unwrap(), request, lease);
            let waited_ms = started.elapsed().as_millis() as u64;
            let TakeOver::CleaningUp(reason) = state else {
                if waited_ms >= POLL.as_millis() as u64 {
                    tracing::info!(job_id = %request.job_id, waited_ms, "waited for an earlier job's cleanup");
                }
                return;
            };
            if started.elapsed() >= limit {
                tracing::warn!(job_id = %request.job_id, waited_ms, reason, "an earlier job's cleanup takes too long to wait for");
                return;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Let an arriving job take over the machine's checkout of its repository,
    /// before space is reclaimed for it. Whatever is in the way leaves that
    /// checkout where it is, and the job starts as it would without it.
    pub(super) fn adopt_boat_checkout(
        &self,
        inner: &mut Inner,
        request: &Run,
        lease: Option<&VerifiedLease>,
    ) {
        if !self.takes_checkouts_over() {
            return;
        }
        // Checkouts belong to the job account; only root can move them.
        if unsafe { libc::geteuid() } != 0 {
            tracing::info!(
                reason = "checkout adoption requires root",
                "checkout not taken over"
            );
            return;
        }
        self.take_over_checkout(inner, request, lease);
    }

    pub(super) fn take_over_checkout(
        &self,
        inner: &mut Inner,
        request: &Run,
        lease: Option<&VerifiedLease>,
    ) {
        let reason = match self.take_over(inner, request, lease) {
            TakeOver::Nothing => return,
            TakeOver::Refused(reason) => reason,
            TakeOver::CleaningUp(reason) => reason.to_owned(),
            TakeOver::Ready => match self.move_boat_checkout(inner, request) {
                Ok(()) => return,
                Err(crate::fork_adoption::MoveError::Refused(error)) => error.to_string(),
                Err(crate::fork_adoption::MoveError::Recovery(error)) => {
                    // The catalog names the older folder again. Nothing of this
                    // job depends on its checkout, so the job still starts.
                    tracing::error!(%error, "cannot undo a checkout move completely");
                    return;
                }
            },
        };
        tracing::info!(job_id = %request.job_id, %reason, "checkout not taken over");
    }

    fn takes_checkouts_over(&self) -> bool {
        self.core.config.boat_profile && !self.core.config.fixed_path_repositories.is_empty()
    }

    pub(super) fn take_over(
        &self,
        inner: &Inner,
        request: &Run,
        lease: Option<&VerifiedLease>,
    ) -> TakeOver {
        let refused = |reason: &str| TakeOver::Refused(reason.to_owned());
        let config = &self.core.config;
        let plan = paths::request(request);
        let key = plan.caller_workspace_key.text();
        let same_repository = |workspace: &Workspace| {
            paths::workspace_record(workspace).repository.caller.text()
                == plan.caller_repository_root.text()
        };
        if !self.takes_checkouts_over()
            || inner.jobs.contains_key(&request.job_id)
            || inner.catalog.workspaces.contains_key(key)
            || !inner.catalog.workspaces.values().any(same_repository)
        {
            return TakeOver::Nothing;
        }
        let donor = match crate::fork_adoption::donor(&inner.catalog, request) {
            Ok(donor) => donor,
            Err(error) => return TakeOver::Refused(error.to_string()),
        };
        let account = lease
            .map(|lease| lease.sub.as_str())
            .filter(|subject| paths::fixed_options::valid_account(subject));
        let fixed = match paths::fixed_paths_for(config, account, request) {
            Ok(Some(fixed)) => fixed.checkout,
            Ok(None) => return refused("the repository has no fixed checkout path"),
            Err(reason) => return refused(reason),
        };
        // The path contains the account, so this also keeps one account's
        // build results from another's job.
        if inner.catalog.workspaces[&donor]
            .fixed_path
            .as_deref()
            .map(Path::new)
            != Some(fixed.as_path())
        {
            return refused("the kept checkout was not used at this job's fixed path");
        }
        if self.admission_closed(inner) {
            return refused("runner is draining");
        }
        if !self.core.quarantined.is_empty() {
            return refused("a quarantined job may still own a checkout");
        }
        if inner.jobs.values().any(|job| job.terminal.is_none())
            || !inner.admitting.is_empty()
            || !inner.admission_saves.is_empty()
            || !inner.preparing.is_empty()
        {
            return refused("another job is not finished");
        }
        if [&donor, key]
            .into_iter()
            .any(|key| inner.source_seals.blocks_caller(key))
        {
            return refused("a source seal is pending");
        }
        // Moving a path ordinary admission would refuse must not happen,
        // notably a bind root itself rather than a checkout below that root.
        if let Err(error) = paths::authorize_run(config, request, false) {
            return TakeOver::Refused(error.to_string());
        }
        if !inner.starting.is_empty()
            || !inner.launching.is_empty()
            || !inner.reserved.is_empty()
            || !inner.finalizing.is_empty()
            || !inner.terminal_saves.is_empty()
            || !inner.base_finishes.is_empty()
            || !inner.base_settling.is_empty()
        {
            return TakeOver::CleaningUp("an earlier job is being settled");
        }
        if !inner.dropping.is_empty() {
            return TakeOver::CleaningUp("a checkout is being trimmed or deleted");
        }
        if self
            .core
            .background_deletes
            .load(std::sync::atomic::Ordering::SeqCst)
            != 0
        {
            return TakeOver::CleaningUp("an earlier job's files are being removed");
        }
        TakeOver::Ready
    }

    /// Rename the donor within its bind mount. A rename between two mounts
    /// fails even on one disk, so the staging name has to be there as well, and
    /// a donor below another root stays where it is.
    fn move_boat_checkout(
        &self,
        inner: &mut Inner,
        request: &Run,
    ) -> Result<(), crate::fork_adoption::MoveError> {
        let config = &self.core.config;
        let donor = crate::fork_adoption::donor(&inner.catalog, request)?;
        let caller = paths::request(request).caller_workspace_key.text();
        let root = match paths::mapped_root(config, caller) {
            Some(root) => &root.host_root,
            None => config
                .owned_workspace_roots
                .iter()
                .filter(|root| Path::new(caller).starts_with(root))
                .max_by_key(|root| root.components().count())
                .ok_or_else(|| invalid("path outside the workspace roots"))?,
        };
        let source = paths::host_path(config, &donor);
        let _tree = crate::tree_access::try_lock(paths::host(&source))
            .ok_or_else(|| invalid("the checkout is being read or deleted"))?;
        self.adopt_checkout(inner, request, root)
    }
}
