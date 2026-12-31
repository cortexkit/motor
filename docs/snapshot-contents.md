# Contract: snapshot contents

A remote job runs against a snapshot of the caller's checkout, not against the
caller's files. `ck-motor` captures the snapshot on the caller's machine as a
Git commit, sends the history the runner lacks as Git bundles, and the runner
checks the commit out at the caller's path. This contract defines what the
snapshot contains. The code is `crates/motor-module/src/snapshot.rs` on the
client and `crates/motor-runner/src/workspace.rs` on the runner.

Rules carry the test that proves them. Tests in
`crates/motor-module/tests/it/` run in the portable suite; "operator-only" marks
a test that runs only in the [server gate](server-gate.md).

## 1. Which checkout

1.1. `workspace_key`, `repository_root` and `cwd` must be absolute. The key must
be the top of a Git worktree, `repository_root` the top of its repository, and
`cwd` inside the key's own checkout, not in a nested repository or another
worktree. A violation refuses the job before capture with
`workspace_key_rejected`. Tests: `cwd_in_nested_checkouts_is_refused_before_snapshot`,
`subdirectories_cannot_pose_as_main_or_linked_roots`,
`main_and_linked_workspaces_are_admitted_by_repository_identity`
(`workspace_capture.rs`).

1.2. Each `--sibling` / `siblings` entry is another repository root captured by
the same rules and sent with the job. A sibling inside the workspace, or a
workspace nested inside a known one, is refused before setup. Tests:
`sibling_inside_a_known_workspace_is_refused_before_setup`,
`nested_workspace_is_refused_before_any_workspace_is_created`
(`crates/motor-runner/src/tests/nested_workspaces.rs`).

1.3. Isolated Linux runners advertising `hello.sibling_paths` accept siblings
in any of their allowed workspace roots, including a caller-root path, not only
beside the repository root.
Existing path components are resolved before authorization and overlap checks;
a symlink cannot escape an allowed root or hide nesting. A disallowed path's
refusal names `allowed_roots`. Siblings, their worktree aliases and workspaces
must not overlap, including siblings with colliding directory names. Tests:
`snapshot_sibling_in_another_allowed_root_is_prepared`,
`snapshot_sibling_path_authorization_refuses_roots_nesting_and_symlink_escape`,
`snapshot_sibling_refuses_nesting_in_known_workspace_or_sibling_by_canonical_path`.

After an in-place sibling checkout is retired, its worktree alias can remain a
dangling host symlink. Snapshot mounts do not need that host checkout. A dangling
alias is accepted only when its target resolves to the declared sibling path;
the virtual alias mount node still receives root, overlap and runner-storage
checks. Other dangling host paths remain refused. Tests:
`snapshot_worktree_with_a_dangling_legacy_sibling_alias_is_admitted`,
`snapshot_worktree_rejects_unrelated_dangling_aliases_and_alias_root_escapes`.

1.4. Older runners, in-place runners and Windows runners still require siblings
to share the repository root's parent directory. For a linked worktree this
means beside its main checkout, not beside the worktree. In-place runners
recreate and share host checkouts; Windows uses mapped staging exports rather
than Linux snapshot mounts. The client checks the runner's Hello before sending
Have, Run, Prepare or bundles, so an unsupported layout refuses before start.
Tests: `in_place_and_windows_siblings_still_require_neighbours`,
`legacy_runner_refuses_non_neighbour_siblings_before_run`,
`new_direct_client_negotiates_gate_mark_with_pinned_runner` (mixed-version gate).

## 2. What goes in

The snapshot's tree starts from `HEAD` and then takes the working tree's
current state:

2.1. Every tracked file, with its working-tree content, including uncommitted
and unstaged changes and deletions. The caller's staged index is not used as
the base; it only contributes rules 2.3 and 2.1.1. A file may also have taken the
place of a whole folder. Test: `a_file_in_place_of_a_committed_folder_is_captured`
(`snapshot.rs`).

2.1.1. A staged rename that changes only upper and lower case reaches the job
under its new name, and new files in a folder renamed that way land in the new
folder. A rename that isn't staged keeps the old name where the caller's disk
ignores case, as a commit would. Test:
`a_folder_renamed_only_in_case_keeps_its_new_name_and_new_files`
(`snapshot/letter_case.rs`).

2.1.2. Two committed files can have names that differ only in upper and lower case.
A disk that ignores case, the usual one on macOS and Windows, has room for only one of
them, and Git reads that file under both names. `ck-motor` sends both as they are
committed. If the file on the disk has a content that is committed under none of the
names, the name it has on the disk gets that content, and the others stay as committed.
The caller reads one line about it. A Windows job refuses such a project. Test:
`two_files_that_share_one_place_on_the_disk_keep_their_own_contents`
(`crates/motor-module/src/snapshot/letter_case.rs`), which shows this only on such a disk.

2.2. Every untracked file that no ignore rule excludes, as Git's standard
exclude rules decide (`.gitignore` files, `.git/info/exclude` and the user's
`core.excludesFile`).

2.3. A file the caller's real index tracks, even if it matches an ignore rule,
as long as it still exists in the working tree. If an ignored folder has taken
the file's place, the file is gone and the folder's contents stay out like other
ignored files. Tests:
`staged_file_under_an_ignored_path_reaches_the_job`,
`an_ignored_folder_in_place_of_a_staged_file_stays_out` (`snapshot.rs`),
`staged_ignored_literal_names_and_deleted_paths_reach_the_job` (`safety.rs`),
`tree_hash_includes_force_added_ignored_inputs_from_the_real_index`
(`crates/motor-runner/src/tests/workspace_snapshots.rs`).

Tracked files inside ignored directories remain source inputs; ignored,
untracked siblings stay out. Capture uses recursive `git add -A -- .`, not an
explicit list of positive pathspecs, because Git can reject an explicitly named
ignored directory even when it contains tracked files. Test:
`tracked_file_under_ignored_directory_is_captured_without_ignored_sibling`
(`snapshot.rs`).

2.4. A tracked submodule stays a gitlink at its recorded commit. Test:
`tracked_submodule_gitlink_is_preserved_in_snapshot` (`workspace_capture.rs`).

2.5. File modes and symlinks are recorded as Git records them: executable bit
and symlink target, not the target's contents. Not covered by a dedicated test
on the Linux path; on Windows see [windows-jobs.md](windows-jobs.md#4-paths).

2.6. When `allow_named_ignored_files` is on, a run can name up to 64 Git-ignored,
untracked files (16 MiB total) in the checkout being captured. Paths must be
relative, use forward slashes, and name regular files without crossing symlinks.
A path that starts with `:` is refused, because older runners read it as Git
pathspec syntax.
Credential-looking names and the exclusions in rules 3.2–3.4 are refused. An
invalid entry refuses the whole run before capture with
`named_ignored_file_rejected`; with the setting off, a non-empty list is refused
with `named_ignored_files_disabled`. An admitted file enters the snapshot with
its bytes and Git file mode. It is read together with the rest of the checkout,
under the rules of section 5. In the job it is like any other snapshot file, so on
Linux it is read-only unless `return_paths` names it. Tests:
`named_ignored_file_enters_snapshot_with_bytes_and_mode`,
`a_named_ignored_file_is_read_again_with_the_source_it_belongs_to` (`snapshot.rs`),
`named_ignored_files_disabled_refuses_before_capture_or_upload`
(`workspace_capture.rs`).

## 3. What stays out

3.1. Untracked files that an ignore rule excludes stay on the caller's machine
unless the caller names them and they pass rule 2.6. The job's working folder
must be in the snapshot, or the run is refused before upload. Tests:
`failed_bundle_deletes_temporary_refs_and_ignored_files_never_transfer`
(`safety.rs`), `named_ignored_file_enters_snapshot_with_bytes_and_mode`
(`workspace_capture.rs`).

3.2. Exclude the root `target` entry and all its descendants regardless of Git
tracking or ignore status; nested directories such as `src/target` are source.
The runner owns the top-level directory as the job's build output. Both capture
and runner verification remove entries inherited from `HEAD`, not just staged
and untracked files. Fingerprinting and the untracked size cap use the same
exclusion, for the workspace and every sibling. Committed target files can
still travel in Git history, but are absent from the snapshot tree and are not
restored as source inputs. Tests:
`workspace_and_sibling_exclude_all_top_level_target_but_keep_nested_target`,
`staged_file_under_target_is_not_sent_and_does_not_block_the_job` (`safety.rs`),
`untracked_top_level_target_does_not_change_snapshot_or_fingerprint`,
`top_level_target_file_symlink_and_repository_are_excluded`,
`nested_target_is_source_but_committed_top_level_target_is_not`,
`untracked_size_cap_excludes_only_top_level_target` (`snapshot.rs`),
`staged_target_paths_never_enter_the_tree_hash`,
`committed_top_level_target_is_excluded_but_nested_target_is_captured`
(`crates/motor-runner/src/tests/workspace_snapshots.rs`).

3.3. An untracked nested repository or linked worktree inside the checkout is
left out, along with its contents. Tests:
`untracked_linked_worktree_and_nested_repo_are_excluded_from_snapshot_tree`,
`head_workspace_job_with_untracked_worktree_and_nested_repo_runs`
(`workspace_capture.rs`).

3.4. Nothing from `.git` is sent except the commits and objects the runner
lacks. Local Git configuration, hooks and the caller's index are not sent.
Not covered by a test.

## 4. The size cap

4.1. The untracked files admitted by rule 2.2, summed over the workspace and
all its siblings, may total at most 2 GiB (`UNTRACKED_CONTENT_LIMIT`,
2147483648 bytes). Tracked files do not count against the cap.

4.2. The check reads only file metadata: regular files and symlinks count at
their own size; a symlink's target and ignored files do not count. Test:
`untracked_size_preflight_excludes_ignored_files_and_symlink_targets`.

4.3. Over the cap, the job is refused before capture or upload with
`snapshot_failed` and `ran: none`. The refusal detail names the total, the
limit and the three largest files. Nothing is sent to the runner. Test:
`oversized_untracked_content_is_refused_before_capture_or_upload`.

The files can still grow until they are captured, so the total is checked again
for the captures the job would use, before upload. Test:
`untracked_content_that_grows_during_the_capture_counts` (`snapshot.rs`).

4.4. A total of exactly 2147483648 bytes is admitted (the comparison is
strictly greater than).

## 5. Consistency

5.1. The capture must see a quiet checkout. `ck-motor` fingerprints the
checkout before and after capture; if it changed, it tries again, up to three
attempts, then refuses with `snapshot_failed`.

Folders can also change because of ignored files, such as a build tool creating a
cache folder. When only folder timestamps or sizes changed and two captures in a
row produced the same tree, the capture is accepted.

A program can write a named ignored file (rule 2.6) all the time, such as a log
or a database. If nothing else changed in the third attempt, the capture is
accepted with the file as that attempt read it. A database copied while it is
written can be inconsistent, so copy it with its own tools first if that matters.

Tests:
`changing_checkout_is_refused_after_three_capture_attempts`,
`a_named_ignored_file_that_never_rests_is_taken_as_it_was_read_last` (`snapshot.rs`),
`one_checkout_change_retries_then_captures_the_quiet_state`,
`capture_fingerprint_detects_transient_untracked_files_and_head_changes`,
`fingerprint_includes_ignored_ignore_and_attribute_files`.

A failed Git command includes its first stderr line in the snapshot refusal
and log. Request and process environment values of at least eight bytes and
snapshot state paths are redacted before selecting the line and applying the
1024-byte limit. Tests:
`failed_git_add_reports_first_stderr_line_with_request_secrets_redacted`,
`snapshots_preserve_head_real_index_status_and_refs_on_success_and_failure`
(`safety.rs`), `snapshot_refusal_keeps_first_error_line_and_redacts_before_bounding`
(`motor.rs`).

5.2. Capture never changes the caller's checkout: `HEAD`, the branch, the real
index, working files and refs stay as they were, on success and on failure.
Temporary refs under `refs/ck-motor/` are deleted, and leftovers older than an
hour are pruned. Tests:
`snapshots_preserve_head_real_index_status_and_refs_on_success_and_failure`
(`safety.rs`), `head_snapshot_leaves_head_branch_real_index_and_working_files_untouched`
(`workspace_capture.rs`).

5.3. The runner recomputes the tree hash of what it checked out and refuses
with `tree_hash_mismatch` when it differs from the hash `ck-motor` sent; the
command does not start. The logged refusal and `refusal_detail` include the
computed tree and up to five differing paths from `git diff-tree`, plus the
number of remaining paths. If the caller's tree cannot be read, the detail
says that comparison is unavailable. Details retain the usual redaction and
1024-byte bound. Tests: `hash_mismatch_and_materialization_failure_never_start`
(`crates/motor-runner/src/tests.rs`),
`mismatch_refusal_names_computed_tree_and_bounded_differing_paths`
(`crates/motor-runner/src/tests/workspace_snapshots.rs`).

5.4. After capture, edits to the checkout do not reach the job, and removing
a linked worktree does not affect it. This applies to the submitted checkout
and its siblings. Deleting the repository that holds the captured Git objects
can still prevent transfer. Tests:
`removed_linked_worktrees_still_deliver_captured_main_and_sibling`,
`deleted_repository_reports_why_the_snapshot_cannot_be_sent`
(`workspace_capture.rs`),
`unsent_hosted_job_with_removed_linked_worktree_restarts_from_capture`,
`a_removed_worktree_can_be_placed_when_no_lease_was_requested_before_the_restart`
(`crates/motor-module/src/motor/restart.rs`).

5.5. `ck-motor` tells the caller when the capture is complete. From the first
progress record with `inputs_captured_at_ms` on, the caller may:

- edit, stage, commit, or switch branches in the checkout and its siblings;
- remove the checkout, if it is a linked Git worktree. If the run names
  `return_paths`, the caller writes those files back into the checkout at the
  end, so it should keep the folder until then.

It must keep the repository that holds the Git objects: the main checkout of a
linked worktree, and each sibling's repository. Objects that no branch needs
yet, such as the snapshot commit of uncommitted edits, must stay too, so don't
run `git gc --prune=now` there while the job waits.

The time covers everything read from the folders: the snapshots of the checkout
and its siblings, named ignored files, the check of `cwd`, `Cargo.lock` (read
from the captured commit), Git dependencies fetched for it, and the resolved
paths that placement uses to recognize the checkout. It is saved together with
the captured commits and only then reported, so a restart of `ck-motor` cannot
need the folders again. A capture that fails or is refused reports no time.
Without the field the caller knows nothing: `ck-motor` may still be copying, may
be an older version, or may still need the checkout because a sibling's Git
data lies inside it. Tests:
`the_checkout_is_free_as_soon_as_progress_says_the_files_are_copied`
(`workspace_capture.rs`),
`a_failed_copy_never_gets_a_time_and_drops_an_earlier_one`,
`an_attach_after_a_restart_starts_with_the_stored_time`
(`crates/motor-module/src/motor/inputs_captured/tests.rs`),
`a_sibling_repository_inside_a_linked_worktree_keeps_the_worktree_needed`
(`snapshot.rs`),
`the_time_is_durable_together_with_the_copy_it_describes`
(`crates/motor-module/src/storage/inputs_captured/tests.rs`).

## 6. Where it lands

6.1. On Linux the runner checks the snapshot out at the same absolute path as
the caller's checkout, so absolute paths in build output, error messages and
`cwd` match the caller's. The destination must lie under an owned workspace
root (default `/Users`; add more with `serve --owned-workspace-root`) or under a
path a caller root maps. Paths outside, including through a symlink, are refused
before anything is written. Tests:
`destination_roots_refuse_run_prepare_and_drop_before_mutation`,
`destination_roots_check_future_paths_symlink_cwd_and_heads`
(`crates/motor-runner/src/tests/workspace_lifetime.rs`).

6.1.1. A caller path under a configured caller prefix is stored at the host
directory the runner owns and bound into the job at the caller's path. The
caller's spelling is what the runner records, reports and mounts; no host path
appears in a record, a refusal or a returned-file manifest. A `/home` checkout
therefore behaves like a `/Users` one, at its own absolute path. Mapped paths
must be in canonical spelling: absolute, with no `.` or `..` component, repeated
separator or trailing slash. Tests:
`mapped_run_executes_in_the_host_checkout_and_returns_files_at_caller_paths`,
`mapped_prepare_materializes_and_records_the_host_checkout`,
`mapped_storage_and_catalog_checks_accept_only_authorized_host_paths`
(`crates/motor-runner/src/tests/caller_authorization.rs`); the wire carries the
same fields for both, as the `/home` vectors in
[the protocol corpus](../test-vectors/exec-remote-v1/README.md) show.

6.2. On Windows the same path is mapped under `C:\m`; see
[windows-jobs.md](windows-jobs.md#4-paths).

6.3. On Linux, Git in the job sees the caller's commit: `HEAD` is the caller's
`HEAD` commit, and the index matches it.
The caller's uncommitted changes therefore show as unstaged changes. A file
the caller added but has not committed is untracked in the job, even if the
caller staged it, so `git ls-files` does not list it. A job submitted while a
merge is being committed on the caller's machine can capture the merge result
as uncommitted changes to the earlier commit; the next job, after the commit,
has the same tree under the new `HEAD`. Test:
`remote_copy_reports_caller_commit_for_head_when_clean_and_dirty`
(`crates/motor-runner/src/tests.rs`); the staged new file case is not covered
by a test.

6.3.1. `CK_REMOTE_SOURCE_CLEAN` is `1` when the primary repository's snapshot
tree exactly matches the sender's `HEAD` tree, `0` when the trees differ, and
absent when the runner cannot tell. Uncommitted edits and any untracked or
explicitly included ignored files that enter the snapshot make it `0`. A build
should stamp `CK_REMOTE_SOURCE_COMMIT` only when `CK_REMOTE_SOURCE_CLEAN` is `1`.
The runner supplies the clean value; caller environment overrides are ignored.

- Linux: `CK_REMOTE_SOURCE_COMMIT` is the sender's `HEAD`.
- Windows: `CK_REMOTE_SOURCE_COMMIT` is ck-motor's snapshot commit: the sender's
  `HEAD` when clean, or a commit made by ck-motor when the trees differ.
- macOS: `CK_REMOTE_SOURCE_COMMIT` is the same snapshot commit as on Windows.
  Both variables reach the job once its image carries the guest agent that
  exports them. Images built before that agent set neither variable.

Tests: `remote_copy_reports_caller_commit_for_head_when_clean_and_dirty`
(`crates/motor-runner/src/tests.rs`),
`windows_job_command_reports_source_cleanliness_without_caller_overrides`
(`crates/motor-runner/src/windows/agent.rs`),
`macos_job_command_reports_source_cleanliness_without_caller_overrides`
(`crates/motor-runner/src/macos/execution_tests.rs`), and
`source_commit_is_forced_and_only_binary_clean_values_pass_through`
(`crates/motor-macagent/src/lib.rs`).

6.3.2. A clone without its full history, such as one made with
`git clone --depth`, names parents that it doesn't have, and a Git bundle can't
express that. When the history of `HEAD` ends at such a commit, the job gets one
stand-in commit without parents in place of `HEAD`. It has the files of `HEAD`,
and its message names the caller's commit. `HEAD`, `git log` and
`CK_REMOTE_SOURCE_COMMIT` in the job then show the stand-in. The same rule holds
for sibling checkouts. Tests:
`a_clone_without_its_full_history_reaches_an_empty_server_mirror`,
`full_history_is_sent_when_only_another_branch_lacks_its_own` (`snapshot.rs`).

6.4. Changes a job makes to the workspace stay on the runner. They are not
copied back; the terminal record lists changed paths in `workspace_changes`.
Not covered by a test in this repository.

## 7. History transfer

7.1. Before uploading, `ck-motor` and the runner exchange which commits each
side has (`have` / `have_reply`), and only missing history is bundled. Test:
`unchanged_random_file_is_excluded_from_second_bundle` (`safety.rs`).

7.1.1. The runner reports a commit only when one of its snapshot or tip refs
reaches it, and pins every reported commit with a `refs/held/<commit>` ref for
six hours. The bundle uses the reported commits as prerequisites, and Git
accepts a prerequisite with no ref only while the history behind it is
complete, which the runner's mirror does not promise once the job or workspace
record that pinned it has expired. Held refs are pruned after six hours and are
not themselves a reason to report a commit again. Tests:
`reported_commit_stays_a_valid_prerequisite_after_its_record_is_pruned`,
`held_refs_expire_and_unreferenced_commits_are_not_reported`
(`crates/motor-runner/src/tests/held_prerequisites.rs`).

7.1.2. One unusable ref in a mirror fails every later bundle fetch into it,
because Git's connectivity check reads every ref. A ref is unusable when its
file is empty or unreadable, or when its commit or that commit's root tree is
missing; an unclean stop can leave any of these. When a bundle fetch fails,
the runner checks the ref files, each ref's commit and root tree, and the
failed bundle's prerequisites, without walking history, and removes the
unusable refs. It never deletes objects, because checkouts borrow them. If it
removed anything, the job is refused before start as `transfer_interrupted`
with a detail starting `mirror_repaired:` that names the refs. The next
attempt's have reply no longer reports them, so the sender bundles what they
pinned. The runner runs the same check on every mirror when it starts.
Tests: `an_empty_mirror_ref_file_is_removed_after_the_fetch_it_breaks`,
`a_mirror_ref_at_a_missing_commit_is_removed_after_the_fetch_it_breaks`,
`startup_removes_unusable_mirror_refs` (same file).

On a server where every job has its own VM, motor-host answers the have question
from its record of what the checkout disk holds. It forgets that record when an
upload is cut off or refused, because a missing commit can be the cause, and the
next job then sends its full history. An upload that is cut off before the job's
VM was started says nothing about the disk, so the record stays. Test:
`an_upload_cut_before_its_vm_started_leaves_the_next_job_a_small_upload`
(`crates/motor-host/tests/it/have_record.rs`).

7.1.3. The have reply lists only the newest held commits: a held commit whose
child is also held is left out, so a snapshot behind a later held commit is not
named. `ck-motor` therefore sends a repository's bundle only when its snapshot
commit is not reachable from the reported commits. When it is reachable it sends
no bundle for that repository, because the runner already has the commit, and
Git would refuse an empty bundle. Tests:
`no_bundle_when_runner_holds_the_snapshot_but_one_when_it_holds_only_head`,
`no_bundle_when_runner_holds_a_descendant_of_the_snapshot`,
`sibling_and_main_bundles_are_skipped_independently`
(`crates/motor-module/src/snapshot.rs`).

7.2. Git dependencies pinned in `Cargo.lock` are sent as separate bundles when
the runner advertises support; older runners receive none. `ck-motor` uses
commits the runner already holds or bundles them from the caller's Cargo Git
cache or ck-motor Git cache. If a required commit is missing from both caches
and the job has no network access, `ck-motor` fetches it on the caller's
computer before it requests a lease or connects to the runner. It accepts HTTPS
and SSH URLs and gives each fetch up to 120 seconds. It asks for the pinned
commit, which comes with its own history. Only if the server refuses that does it
fetch all branches and tags. For SSH it takes the program
that the person set for Git (`core.sshCommand`, `GIT_SSH_COMMAND` or `GIT_SSH`)
and adds the option that keeps OpenSSH or PuTTY's `plink` from asking questions.
Git and its helpers have no terminal there. The cache folder of Cargo is found
whatever the letter case of the dependency's name; the commit decides. Bare repositories live in
`git-deps/` under ck-motor's storage root. At startup, `ck-motor` removes
entries unused for 30 days, except ones a job is using at that moment. A commit counts
as present there only if its fetch came to its end, which `refs/ck-motor/dep/<commit>`
says; one without that ref is fetched again. If a copy lacks files all the same, the
refusal names the dependency. If the
fetch fails or the URL is unsupported, the job is refused before upload. The
refusal names the dependency and suggests running `cargo fetch` in the checkout
or running the job with network access. For jobs with network access, missing
commits are left to the job's Cargo to fetch. Linux jobs have network access
[by default](module.md#linux-network-access), even when the caller doesn't
request it. A `git+file://` source in a
captured `Cargo.lock` refuses the job before a lease is requested or anything is
uploaded, even when the job has network access. The refusal names the package,
the main or numbered sibling checkout, and the relative path to `Cargo.lock`.
It omits the local URL. Use an HTTPS or SSH Git URL or a path dependency. Tests:
`transfer_bundles_twice_with_git_dependency` (`snapshot.rs`),
`run_lockfile_source_is_commit_not_worktree`,
`old_runner_without_capability_receives_no_dependency_chunks`,
`cached_dependency_is_offered_without_changing_snapshot`, and
`locked_git_fetch_failure_refuses_before_upload` (`git_dependencies.rs`);
`local_git_dependency_refuses_before_requesting_a_lease` and
`local_git_dependency_identifies_the_sibling_with_the_nested_lockfile`
(`snapshot_detail_tests.rs`);
`offline_locked_git_dependency_is_fetched_and_reused` (`snapshot.rs`).

7.2.1. When the runner's `hello` advertises `dependency_deltas`, `ck-motor`
leaves out of a dependency bundle the history the runner already holds for the
same URL. It excludes each commit the runner reports whose commit and root tree
are in the Git cache the bundle is made from; such a commit need not be an
ancestor of the locked one. If the reported commits already contain the locked
commit, the job names it without a bundle, and the runner finds the object in
its mirror. If no reported commit is in the cache, or Git can't bundle the
difference, the bundle carries the full history. Tests:
`git_dependency_bundle_leaves_out_history_the_runner_holds` (`snapshot.rs`),
`next_locked_commit_uploads_only_what_the_runner_lacks` (`git_dependencies.rs`).

7.2.2. Before it imports anything, the runner checks each dependency bundle in
a new repository of its own. A bundle must carry exactly the ref it declares.
Without prerequisites it must also carry its full history. With prerequisites,
each one must be a commit under `refs/ck-motor/dep/` in the mirror of that URL,
or an ancestor of one: such a ref is written only after the commit's whole
history was checked, while an object that is merely present may lack its
parents. Git names the commits where the new history leaves the held one, so
they often have no ref of their own. Any other prerequisite refuses the job
before start as `transfer_interrupted`. The checking repository reads the
mirror's objects without copying them and holds the mirror's lock meanwhile, and
Git verifies the new history down to the prerequisites. An image's Git seed
accepts no prerequisites. Tests:
`dependency_delta_on_held_history_builds_offline`,
`dependency_prerequisite_without_a_dependency_ref_is_missing_history`,
`dependency_delta_that_hides_a_missing_parent_is_refused`,
`unterminated_or_malformed_dependency_header_is_refused`,
`two_ref_dependency_bundle_is_refused_before_any_import`
(`crates/motor-runner/src/tests/git_dependencies.rs`),
`seed_refuses_a_dependency_delta_even_on_held_history`
(`crates/motor-runner/src/tests/git_seed.rs`).
