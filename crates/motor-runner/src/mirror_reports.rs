use super::*;

impl Runner {
    pub(super) fn report_imported_refs(&self, request: &Run) -> io::Result<()> {
        let Some(events) = self.tenant_events().filter(|e| e.reports_enabled()) else {
            return Ok(());
        };
        let root = paths::request(request).caller_repository_root.text();
        for repository in request
            .bundles
            .iter()
            .map(|b| &b.repository)
            .collect::<BTreeSet<_>>()
        {
            let mut refs = Vec::new();
            for (repo, commit) in std::iter::once((root.as_str(), request.snapshot_commit.as_str()))
                .chain(
                    request
                        .siblings
                        .iter()
                        .map(|s| (paths::sibling(s).caller.text().as_str(), s.commit.as_str())),
                )
            {
                if repo == repository {
                    refs.push(MirrorRef {
                        repository: Some(repository.clone()),
                        dependency: None,
                        reference: format!("refs/snapshots/{commit}"),
                        commit: commit.to_owned(),
                    });
                }
            }
            if repository == root && !request.integration_tip.is_empty() {
                refs.push(MirrorRef {
                    repository: Some(repository.clone()),
                    dependency: None,
                    reference: format!("refs/tips/{}", request.integration_tip),
                    commit: request.integration_tip.clone(),
                });
            }
            events.mirror_refs(true, &self.core.trees.mirror(repository), refs)?;
        }
        for dependency in &request.git_dependencies {
            if dependency.bundle.is_none() {
                continue;
            }
            let refs = dependency
                .commits
                .iter()
                .map(|commit| MirrorRef {
                    repository: None,
                    dependency: Some(dependency.url.clone()),
                    reference: format!("refs/ck-motor/dep/{commit}"),
                    commit: commit.clone(),
                })
                .collect();
            events.mirror_refs(
                true,
                &self.core.trees.dependency_mirror(&dependency.url),
                refs,
            )?;
        }
        Ok(())
    }

    /// Queue a report of refs about to be deleted from one mirror. `kept` lists
    /// the mirror's remaining snapshot and tip refs.
    ///
    /// motor-host forgets every pin of a retired commit in that mirror, whatever
    /// the pin is called. Retiring the temporary ref of a have reply must
    /// therefore stay silent while a snapshot or tip still pins the commit:
    /// otherwise the host answers that the disk lacks it, and the next build
    /// uploads the whole history again. A temporary ref doesn't count as a pin,
    /// because it is gone at the next start. The host may hear of a retirement
    /// too early, but must never keep a commit whose last pin is deleted.
    pub(super) fn report_retired_refs(
        &self,
        mirror: &Path,
        retired: &[(String, String)],
        kept: &[(String, String)],
    ) -> io::Result<()> {
        let Some(events) = self.tenant_events().filter(|e| e.reports_enabled()) else {
            return Ok(());
        };
        let pinned: BTreeSet<&str> = kept
            .iter()
            .filter(|(reference, _)| !reference.starts_with(workspace::HELD_REFS))
            .map(|(_, commit)| commit.as_str())
            .collect();
        let retired: Vec<_> = retired
            .iter()
            .filter(|(_, commit)| !pinned.contains(commit.as_str()))
            .collect();
        if retired.is_empty() {
            return Ok(());
        }
        let (repository, dependency) = workspace::mirror_identity(mirror);
        let refs = retired
            .into_iter()
            .map(|(reference, commit)| MirrorRef {
                repository: repository.clone(),
                dependency: dependency.clone(),
                reference: reference.clone(),
                commit: commit.clone(),
            })
            .collect();
        // Queue retirements before deletion so motor-host can discard its cached
        // list of held commits even if the event channel detaches.
        events.mirror_refs(false, mirror, refs)
    }

    pub(super) fn report_retired_mirror(&self, mirror: &Path) -> io::Result<()> {
        if !self.tenant_events().is_some_and(|e| e.reports_enabled()) {
            return Ok(());
        }
        if !mirror.exists() {
            return Ok(());
        }
        let listed = workspace::git(
            mirror,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )?;
        self.report_retired_refs(mirror, &refs_with_commits(&listed), &[])
    }
}

/// The refs in a `for-each-ref --format=%(refname) %(objectname)` listing.
pub(super) fn refs_with_commits(listed: &str) -> Vec<(String, String)> {
    listed
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(reference, commit)| (reference.to_owned(), commit.to_owned()))
        .collect()
}
