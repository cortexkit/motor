use super::*;

impl Motor {
    /// Capture a new submission's tree. A refused capture sends its terminal
    /// before returning `None`, so placement cannot proceed with partial data.
    pub(super) async fn capture_for_run(
        &self,
        id: Uuid,
        request: &RunRequest,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<Option<Snapshots>> {
        let config = self.config.clone();
        let r = request.clone();
        let valid = tokio::task::spawn_blocking(move || {
            snapshot::validate(&config, &r.workspace_key, &r.repository_root, &r.cwd)
        })
        .await
        .map_err(io::Error::other)?;
        if let Err(error) = valid {
            tracing::warn!(job_id = %id, check = %error, "workspace key refused");
            self.refused(
                id,
                RefusalReason::WorkspaceKeyRejected,
                None,
                Some(error.to_string()),
                tx,
            )
            .await?;
            return Ok(None);
        }
        let config = self.config.clone();
        let r = request.clone();
        let parent = self.spool_root.clone();
        let storage = self.storage.clone();
        let cache = self.git_dependency_cache.clone();
        let snapshots = tokio::task::spawn_blocking(move || {
            // Read named files from the selected worktree, not the main checkout.
            let named =
                snapshot::named_ignored::read(Path::new(&r.workspace_key), &r.ignored_files)?;
            Ok::<_, String>(
                Snapshots::build_with_named(
                    &config,
                    &r.workspace_key,
                    &r.repository_root,
                    &r.siblings,
                    &parent,
                    id,
                    None,
                    &storage,
                    &named,
                )
                .and_then(|snapshots| {
                    snapshots
                        .with_fetched_git_dependencies(&cache, r.network == Some(Network::Outbound))
                }),
            )
        })
        .await
        .map_err(io::Error::other)?;
        let snapshots = match snapshots {
            Ok(Ok(snapshots)) => snapshots,
            Err(detail) => {
                self.refused(
                    id,
                    RefusalReason::NamedIgnoredFileRejected,
                    None,
                    Some(detail),
                    tx,
                )
                .await?;
                return Ok(None);
            }
            Ok(Err(failure)) => {
                let detail = snapshot_refusal_detail(
                    failure.check,
                    &self.spool_root,
                    request.env.values().cloned(),
                );
                tracing::warn!(job_id = %id, check = detail, "snapshot refused");
                self.refused(
                    id,
                    RefusalReason::SnapshotFailed,
                    failure.tree_hash,
                    Some(detail),
                    tx,
                )
                .await?;
                return Ok(None);
            }
        };
        self.storage
            .save_snapshot(id, serde_json::to_value(snapshots.capture())?)?;
        Ok(Some(snapshots))
    }
}

pub(super) fn snapshot_refusal_detail(
    mut detail: String,
    spool_root: &Path,
    environment_values: impl IntoIterator<Item = String>,
) -> String {
    // Skip short environment values such as "0" so redaction does not replace
    // unrelated diagnostic text.
    let mut redactions: Vec<_> = environment_values
        .into_iter()
        .chain(std::env::vars_os().filter_map(|(_, value)| value.into_string().ok()))
        .filter(|value| value.len() >= 8)
        .map(|value| (value, "client environment"))
        .collect();
    for path in [Some(spool_root), spool_root.parent()]
        .into_iter()
        .flatten()
    {
        if path != Path::new("/") && !path.as_os_str().is_empty() {
            redactions.push((path.to_string_lossy().into_owned(), "snapshot state"));
        }
    }
    redactions.sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
    for (value, replacement) in redactions {
        detail = detail.replace(&value, replacement);
    }
    // Redact before taking a line or truncating so a multiline secret cannot
    // leave an exposed prefix in the diagnostic.
    bounded_detail(detail.lines().next().unwrap_or_default().to_owned())
}
