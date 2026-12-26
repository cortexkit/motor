//! Pruning mirror refs that no record or recent have reply still holds.
//!
//! `ref_mutation` keeps a ref that a job pins from being deleted between
//! working out which refs are held and deleting the rest. A pass over every
//! mirror can take many seconds, and `have` and fetches wait on the same lock,
//! so the prune takes it for one mirror at a time: it lists the mirrors
//! without the lock, then, for each mirror, takes the lock, recomputes that
//! mirror's held refs from the current state and deletes the others before
//! releasing it again.

use super::*;

impl Runner {
    pub(super) fn prune_refs(&self) -> io::Result<()> {
        if !self.core.quarantined.is_empty() {
            return Ok(());
        }
        let mut mirrors: BTreeSet<PathBuf> = self
            .held_refs_by_mirror(&self.core.inner.lock().unwrap())
            .into_keys()
            .collect();
        // Commits a recent have reply reported stay pinned until their bundle
        // can have arrived; expired offers are forgotten and their refs pruned.
        let now = self.now();
        {
            let mut offers = self.core.held_offers.lock().unwrap();
            offers.retain(|_, commits| {
                commits.retain(|_, expires| *expires > now);
                !commits.is_empty()
            });
            mirrors.extend(offers.keys().cloned());
        }
        // Expired records may be the last mention of a repository. Enumerate
        // mirrors too, so their unheld refs are pruned after that record expires.
        for entry in fs::read_dir(&self.core.trees.mirrors)? {
            let path = entry?.path();
            if path.is_dir() {
                mirrors.insert(path);
            }
        }
        for mirror in mirrors {
            // Between mirrors no lock is held, so a waiting have reply or ref
            // pin goes ahead here instead of waiting for the whole pass.
            self.long_work("prune_refs_wait");
            let _refs = self.core.ref_mutation.lock().unwrap();
            self.prune_mirror_refs(&mirror, now)?;
        }
        Ok(())
    }

    /// Delete the refs in one mirror that nothing holds. The caller holds
    /// `ref_mutation`, so the held refs computed here stay held until the
    /// deletion is done.
    fn prune_mirror_refs(&self, mirror: &Path, now: u64) -> io::Result<()> {
        if !mirror.exists() {
            return Ok(());
        }
        let mut held = self
            .held_refs_by_mirror(&self.core.inner.lock().unwrap())
            .remove(mirror)
            .unwrap_or_default();
        if let Some(commits) = self.core.held_offers.lock().unwrap().get(mirror) {
            held.extend(
                commits
                    .iter()
                    .filter(|(_, expires)| **expires > now)
                    .map(|(commit, _)| format!("{}{commit}", workspace::HELD_REFS)),
            );
        }
        self.long_work("prune_refs_git");
        let refs = workspace::git(
            mirror,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/snapshots",
                "refs/tips",
                workspace::HELD_REFS,
            ],
        )?;
        let (kept, stale): (Vec<_>, Vec<_>) = mirror_reports::refs_with_commits(&refs)
            .into_iter()
            .partition(|(reference, _)| held.contains(reference));
        if stale.is_empty() {
            return Ok(());
        }
        self.report_retired_refs(mirror, &stale, &kept)?;
        let stale: Vec<_> = stale.into_iter().map(|(reference, _)| reference).collect();
        workspace::delete_refs(mirror, &stale)
    }

    /// The snapshot and tip refs the runner's records hold, by mirror. Every
    /// repository a record names gets an entry, with no refs when its records
    /// hold none, so the mirrors of known repositories are always pruned.
    /// Have-reply offers are not included; they are tracked in `held_offers`.
    fn held_refs_by_mirror(&self, inner: &Inner) -> BTreeMap<PathBuf, BTreeSet<String>> {
        let mut known = BTreeSet::new();
        let mut held = BTreeMap::<String, BTreeSet<String>>::new();
        fn snapshot(
            known: &mut BTreeSet<String>,
            held: &mut BTreeMap<String, BTreeSet<String>>,
            root: &str,
            commit: &str,
            siblings: &[SiblingSnapshot],
        ) {
            known.insert(root.to_string());
            held.entry(root.to_string())
                .or_default()
                .insert(format!("refs/snapshots/{commit}"));
            for s in siblings {
                known.insert(paths::sibling(s).caller.text().clone());
                held.entry(paths::sibling(s).caller.text().clone())
                    .or_default()
                    .insert(format!("refs/snapshots/{}", s.commit));
            }
        }
        for w in inner.catalog.workspaces.values() {
            snapshot(
                &mut known,
                &mut held,
                paths::workspace_record(w).repository.caller.text(),
                &w.snapshot,
                paths::workspace_record(w).caller_siblings,
            );
        }
        for job in inner.jobs.values() {
            if let Some(r) = &job.request {
                known.insert(paths::request(r).caller_repository_root.text().clone());
                for s in &r.siblings {
                    known.insert(paths::sibling(s).caller.text().clone());
                }
                if !job.base {
                    snapshot(
                        &mut known,
                        &mut held,
                        paths::request(r).caller_repository_root.text(),
                        &r.snapshot_commit,
                        &r.siblings,
                    );
                    held.entry(paths::request(r).caller_repository_root.text().clone())
                        .or_default()
                        .insert(format!("refs/tips/{}", r.integration_tip));
                }
            }
        }
        for t in inner.catalog.transferred.values() {
            snapshot(
                &mut known,
                &mut held,
                paths::retained_transfer(t).repository.caller.text(),
                &t.snapshot,
                paths::retained_transfer(t).caller_siblings,
            );
            held.entry(paths::retained_transfer(t).repository.caller.text().clone())
                .or_default()
                .insert(format!("refs/tips/{}", t.tip));
        }
        for p in inner.preparing.values() {
            snapshot(
                &mut known,
                &mut held,
                paths::request(p).caller_repository_root.text(),
                &p.base_commit,
                &p.siblings,
            );
            held.entry(paths::request(p).caller_repository_root.text().clone())
                .or_default()
                .insert(format!("refs/tips/{}", p.integration_tip));
        }
        for r in inner.reserved.values() {
            snapshot(&mut known, &mut held, &r.repository, &r.commit, &r.siblings);
        }
        for (root, g) in crate::caller_path::entries(&inner.catalog.repositories)
            .map(|(path, record)| (path.caller.text(), record))
        {
            known.insert(root.clone());
            if let Some(commit) = &g.commit {
                held.entry(root.clone())
                    .or_default()
                    .insert(format!("refs/tips/{commit}"));
            }
        }
        for checkout in inner.catalog.legacy_checkouts.values() {
            known.insert(paths::legacy_checkout(checkout).caller.text().clone());
            if let Some(tip) = &checkout.tip {
                held.entry(paths::legacy_checkout(checkout).caller.text().clone())
                    .or_default()
                    .insert(format!("refs/tips/{tip}"));
            }
        }
        for job in inner
            .jobs
            .values()
            .filter(|j| j.base && j.terminal.is_none())
        {
            let r = job.request.as_ref().unwrap();
            held.entry(paths::request(r).caller_repository_root.text().clone())
                .or_default()
                .insert(format!("refs/tips/{}", r.integration_tip));
            for s in &r.siblings {
                held.entry(paths::sibling(s).caller.text().clone())
                    .or_default()
                    .insert(format!("refs/snapshots/{}", s.commit));
            }
        }
        known
            .into_iter()
            .map(|root| {
                (
                    self.core.trees.mirror(&root),
                    held.remove(&root).unwrap_or_default(),
                )
            })
            .collect()
    }
}
