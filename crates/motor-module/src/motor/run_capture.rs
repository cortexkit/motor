use super::*;
use crate::local_files::{canonicalize, to_git};

impl Motor {
    /// Capture a new submission's tree. A refused capture sends its terminal
    /// before returning `None`, so placement cannot proceed with partial data.
    pub(super) async fn capture_for_run(
        &self,
        id: Uuid,
        request: &RunRequest,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        progress: &progress::Reporter,
    ) -> io::Result<Option<Snapshots>> {
        // The folder is about to be read again, so an earlier copy no longer
        // says anything about it.
        self.storage.clear_inputs_captured(id)?;
        let r = request.clone();
        let valid = tokio::task::spawn_blocking(move || {
            snapshot::validate(&r.workspace_key, &r.repository_root, &r.cwd)?;
            // Compare resolved paths, as validation does: a caller may spell the
            // working folder through a link (macOS /var is /private/var).
            let key = canonicalize(&r.workspace_key)?;
            canonicalize(&r.cwd)?
                .strip_prefix(&key)
                .map(|relative| relative.components().collect::<PathBuf>())
                .map_err(|_| io::Error::other("cwd is outside workspace key"))
        })
        .await
        .map_err(io::Error::other)?;
        let relative_cwd = match valid {
            Ok(relative_cwd) => relative_cwd,
            Err(error) => {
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
        };
        let config = self.config.clone();
        let r = request.clone();
        let parent = self.spool_root.clone();
        let cache = self.git_dependency_cache.clone();
        let cwd = relative_cwd.clone();
        let snapshots = tokio::task::spawn_blocking(move || {
            // Refuse unsuitable names before anything is copied. The copy reads the
            // files again, together with the source around them. Named files are in
            // the selected worktree, not the main checkout.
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
                    &r.ignored_files,
                )
                .and_then(|snapshots| {
                    if !snapshot_contains_cwd(&snapshots.main, &cwd)? {
                        return Ok(None);
                    }
                    snapshots
                        .with_fetched_git_dependencies(&cache, r.network == Some(Network::Outbound))
                        .map(Some)
                }),
            )
        })
        .await
        .map_err(io::Error::other)?;
        let snapshots = match snapshots {
            Ok(Ok(Some(snapshots))) => snapshots,
            Ok(Ok(None)) => {
                let cwd = to_git(&relative_cwd);
                let cwd = Path::new(&cwd).display();
                // Hosted refusals already log the detail in refused_terminal.
                if self.hosted_state(id).is_none() {
                    tracing::warn!(job_id = %id, %cwd, "job working folder is not in the snapshot");
                }
                self.refused(
                    id,
                    RefusalReason::WorkspaceKeyRejected,
                    None,
                    Some(format!(
                        "working folder {cwd} is not in the snapshot: it is git-ignored or holds no files the snapshot includes; run from a folder with files in the snapshot"
                    )),
                    tx,
                )
                .await?;
                return Ok(None);
            }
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
        // Placement, upload and a later restart work from the saved capture and
        // from Git objects outside the checkout, so from here on the caller may
        // change the folder.
        let captured =
            snapshots
                .outlive_checkout()
                .then(|| crate::storage::inputs_captured::InputsCaptured {
                    at_ms: crate::storage::now_ms(),
                    progress: request.progress(),
                });
        self.storage
            .save_snapshot(id, serde_json::to_value(snapshots.capture())?, captured)?;
        // Announce only what is durable: after a crash before this write the
        // saved copy would be missing.
        match captured {
            Some(captured) => progress.inputs_captured(captured.at_ms),
            None => tracing::info!(job_id = %id,
                "the job still needs the checkout after the copy, so its caller is not told that it is free"),
        }
        let files = std::iter::once(&snapshots.main).chain(&snapshots.siblings);
        let shared: Vec<_> = files.flat_map(|s| s.shared_files.clone()).collect();
        if let Some(notice) = snapshot::letter_case::notice(&shared).filter(|_| request.progress())
        {
            let notice = Progress::new(ProgressPhase::PlacementWait, 0, Some(notice))
                .map_err(io::Error::other)?
                .with_job_id(id);
            emit(tx, StreamRecord::Progress(notice)).await?;
        }
        Ok(Some(snapshots))
    }
}

fn snapshot_contains_cwd(main: &snapshot::Snapshot, cwd: &Path) -> Result<bool, snapshot::Failure> {
    if cwd.as_os_str().is_empty() {
        return Ok(true);
    }
    let entry = snapshot::output_bytes(
        snapshot::command(main.git_dir())
            .args(["--literal-pathspecs", "ls-tree", "-z", &main.commit, "--"])
            .arg(to_git(cwd)),
    )
    .map_err(|_| snapshot::Failure {
        tree_hash: Some(main.tree_hash.clone()),
        check: "cannot read the working folder from the snapshot tree".into(),
    })?;
    Ok(entry.starts_with(b"040000 tree "))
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
