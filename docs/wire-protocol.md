# Contract: the wire protocol

`ck-motor` and `motor-runner` talk over one framed protocol, version 1. For a
broker-placed registered host, `ck-motor` connects over TLS to `motor-host`,
checks the TLS public-key pin in the broker's grant, and presents the lease;
`motor-host` relays the protocol to its runner. The provider's SSH proxy is only
for Linux overflow sandboxes, which `ck-motor` reaches with credentials from the
lease. Operators use the runner's local socket for `drain` and `resume`. This
contract defines the framing, the frames, the closed vocabularies, and the rules
for deciding whether a command ran.

Two layers share these words:

- The caller-facing types (`RunRequest`, `StreamRecord`, `TerminalRecord`,
  `Outcome`, `RefusalReason`, `Ran`, `Killed`, `Platform`, `Network`) come from
  the published crate `cortexkit-exec-remote-types`, re-exported by
  `motor-protocol`. Callers such as AFT see these through the `exec-remote/v1`
  module operations.
- The frames below are motor's own, in `crates/motor-protocol/src/types.rs` and
  `codec.rs`. They carry snapshots, queue control and job streams between
  `ck-motor` and the runner.

The synthetic corpus in [`test-vectors/exec-remote-v1/`](../test-vectors/exec-remote-v1/README.md)
pins example bytes for every frame and outcome. Rules below name the test that
proves them; protocol tests live in `crates/motor-protocol/tests/it/`.

## 1. Framing

1.1. A frame is a four-byte big-endian unsigned length, then exactly that many
bytes of UTF-8 JSON, or of a payload record (1.6). No delimiter or newline
follows. Test:
`codec_pins_big_endian_prefix_and_detects_truncation` (`contract.rs`).

1.2. The body may be at most 1 MiB (`MAX_FRAME_BYTES`, 1048576 bytes). A
body of exactly that size is accepted. A larger length prefix is refused before
the body is read or allocated, and a writer refuses to emit an oversized frame
without writing anything. Tests:
`frame_limit_accepts_boundary_and_bundle_chunks_and_rejects_oversized_writes`,
`oversized_header_is_refused_before_reading_body`,
`asynchronous_oversized_header_is_refused_before_reading_body`.

1.3. End of stream at a frame boundary is a clean close; inside a frame it is an
error. Test: `codec_pins_big_endian_prefix_and_detects_truncation`.

1.4. Byte payloads (`bytes`, `data`) are standard padded base64 and may hold
any bytes, including split or invalid UTF-8. Other base64 forms are refused.
Test: `byte_payloads_preserve_split_utf8_and_reject_invalid_base64`.

1.5. `job_id` and `transfer_id` are UUIDv7 strings. The codec checks UUID
syntax; the version is the producer's policy. Not covered by a test.

1.6. A `bundle_chunk` or `return_chunk` can travel as a payload record. Its body
holds the file bytes as they are, so it saves the third that base64 adds:

`0x00 | header length (u32, big endian) | header | file bytes`

The header is the frame's JSON with an empty `data`. A JSON body begins with `{`,
so the first byte tells the two apart. A reader makes the ordinary frame of the
record. Sequence numbers, offsets and all limits stay the same, because they count
file bytes. The connection ends, as after any malformed frame, if the header is
broken or longer than the body, if its `data` isn't empty, or if it has any other
`type`, even one that the reader doesn't know. Tests:
`both_chunk_kinds_round_trip_as_payload_records`,
`a_payload_record_body_may_be_exactly_one_mebibyte`,
`malformed_payload_records_end_the_connection`,
`random_bodies_never_panic_a_reader` and, for the recorded bytes in the corpus,
`recorded_payload_records_keep_their_bytes_and_meaning`
(`crates/motor-protocol/tests/it/payload_records.rs`).

1.7. A peer sends a payload record only if the `hello` that it got on the same
connection has `payload_records: true`. A peer that doesn't know the record would
drop the connection. Every new connection of a job decides again, so one upload,
or one replay, can be partly JSON and partly payload records. Tests:
`uploads_are_payload_records_only_on_a_connection_that_offered_them`
(`crates/motor-module/src/transport_payload_tests.rs`),
`returned_files_are_payload_records_only_for_the_connection_that_asked`
(`crates/motor-host/src/server/job/tests/replay_tests/payload_record_tests.rs`).

1.8. `ck-motor` offers payload records on every connection. Of the servers, only a
`motor-host` that runs one VM per job offers them. Its connection to the job's
runner stays JSON: it turns an uploaded record into a JSON frame before the frame
goes to the runner or into the queued upload on disk, and it takes
`payload_records` out of the `hello` that it hands on. It ends the connection on a
record whose JSON frame would be larger than 1 MiB. The stored replay keeps JSON
frames, so an earlier version of `motor-host` can read it. The host turns a stored
`return_chunk` into a record while it sends it. Other hosts and overflow sandboxes
pass frames through and offer nothing. Tests:
`an_upload_in_payload_records_reaches_the_runner_as_json_frames`,
`an_upload_cut_inside_a_payload_record_proves_that_nothing_started`,
`an_answer_never_splits_a_payload_record`,
`a_client_connection_ends_on_a_record_the_runner_could_not_take`
(`payload_record_tests.rs`, as in 1.7) and
`ten_megabytes_of_random_data_cost_less_than_ten_point_one_on_the_line`
(`crates/motor-module/src/motor/upload_cancel_tests/payload_record_tests.rs`).

## 2. Frames

Every frame is a JSON object with a `type` field; its other fields sit beside
it. For a payload record, that object is the header.

| `type` | Direction | Purpose |
| --- | --- | --- |
| `hello` | both | Protocol version and capabilities (section 3). Always the first frame. |
| `have` / `have_reply` | client → runner / reply | Which commits and Git dependencies the runner already has. |
| `run` | client → runner | Submit a job: workspace, command, filtered environment, snapshot commit, tree hash, siblings, bundle manifest, optional `weight_hint`, `timeout`, `queue_wait_limit_s`, `platform`, `network`, `workspace_kind`, `gate_job`. |
| `accepted` | runner → client | The job is durably accepted; carries queue position, granted network and platform echo. |
| `bundle_chunk` | client → runner | Bundle bytes by bundle index and offset. Can be a payload record (1.6). |
| `started` | runner → client | The job took capacity and began; carries `seq`, counted queue wait (8.1), start time, optional `path_mapping`. |
| `output` | runner → client | Sequenced stdout or stderr bytes. |
| `heartbeat` | runner → client | Keeps the stream alive; optional `queue_wait_ms` while waiting for capacity, optional `setup` while the checkout is prepared (8.1). |
| `terminal` | runner → client | The job's final record. Ends the job's stream. |
| `refusal` | runner → client | Refuses a `run` (with `job_id`) or `prepare` (with `transfer_id`) before start: `reason`, optional `detail`, `retry_after_ms`, `disk_full`. |
| `withdraw` / `withdraw_reply` | client → runner / reply | Ask to withdraw a queued job; answer `withdrawn` or `started`. |
| `attach` | client → runner | Replay and follow a job's stream from `from_seq`. |
| `cancel` / `cancel_reply` | client → runner / reply | Durable, idempotent cancellation. |
| `prepare`, `prepare_accepted`, `prepared` | both | Prepare a workspace without a command. |
| `drop` / `drop_reply` | both | Remove a workspace; reply has `dropped` and `cancelled_jobs`. |
| `status` / `status_reply` | both | Aggregate runner status. |
| `job_status` / `job_status_reply` | both | One job's state. |
| `drain` / `drain_reply`, `resume` / `resume_reply` | operator ↔ runner | Close and reopen admission; see [drain-and-rollback.md](drain-and-rollback.md). |

`withdraw.spill: true` marks a client leaving the capacity queue to try a hosted
runner. Absent or false retains ordinary queue-wait refusal accounting; false
is omitted on the wire. The withdrawal eligibility and no-start proof are
unchanged: the terminal retains `queue_wait_exceeded` with `ran: none`, and its
detail begins `spill_withdrawal: `. The runner counts these jobs separately as
`health.queue_wait_1h.spill_withdrawals`, not in hourly or per-repository queue-wait
refusals. A spill withdrawal never carries `retry_after_ms` (5.6). The new count defaults to zero and is omitted at zero. Older runners
ignore the spill flag and continue counting it as a refusal; older clients
remain compatible but cannot identify their spills. Tests:
`spill_withdrawal_fields_are_additive_and_omitted_at_default`,
`spill_withdrawal_is_not_a_queue_wait_refusal`, and
`spill_withdrawals_are_exposed_but_not_reported_as_refusals`.
A client that sent `spill: true` moves the job to a hosted runner when the
terminal carries that detail prefix, even if a heartbeat without
`queue_wait_ms` (the runner has already withdrawn the job) arrived before the
terminal. Test:
`spill_request_survives_a_heartbeat_without_queue_wait_before_the_terminal`
(`crates/motor-module/src/spill.rs`).

## 3. Hello and capabilities

3.1. Each side sends `hello` with `protocol_version: 1`. On a mismatch the
runner replies and closes; the client refuses the job with
`runner_version_mismatch` and does not retry. Test:
`version_mismatch_does_not_retry_the_handshake`
(`crates/motor-module/src/transport_retry_tests.rs`).

3.2. Capabilities are optional fields of `hello`. Absent means false or empty,
and a false or empty value is omitted, so a peer that knows none of them sends
the original bytes. Test: `hello_without_started_capability_keeps_legacy_wire_bytes`.

| Field | Meaning when set |
| --- | --- |
| `started: true` | The client accepts `started` records (section 6). |
| `default_branch_tip` | Recognized for compatibility. Current peers omit it. |
| `gate_jobs: true` | The peer understands `run.gate_job`; see [scheduling.md](scheduling.md#queue-order). Test: `gate_capability_and_mark_are_additive_motor_only_fields`. |
| `sibling_paths: true` | The runner mounts sibling snapshots at any authorized workspace path, not only beside the repository root. Only snapshot-mode Linux runners advertise it; absence retains the neighbour rule for Run and Prepare. Tests: `hello_sibling_paths_capability_is_additive_and_defaults_false`, `sibling_paths_capability_tracks_snapshot_mode`. |
| `dependency_deltas: true` | The runner accepts a Git dependency bundle with prerequisites when its mirror of the same URL already holds their checked history; see [snapshot-contents.md](snapshot-contents.md#7-history-transfer). Without it, a client sends every dependency bundle with its full history. Tests: `hello_dependency_deltas_capability_is_additive_and_defaults_false`, `users_runner_hello_matches_pre_mapping_bytes`, `image_hello_offers_dependency_deltas_to_every_client`. |
| `payload_records: true` | The sender of this `hello` reads file chunks as payload records (1.6, 1.7) on this connection. Test: `hello_payload_records_capability_is_additive_and_defaults_false`. |
| `platforms: ["windows"]` | The runner serves Windows jobs; see [windows-jobs.md](windows-jobs.md). Test: `windows_hello_advertises_explicit_platforms`. |

`run.integration_tip` and `prepare.integration_tip` remain readable for
compatibility. Current clients do not send a nonempty tip and the runner does
not use it.

3.3. Unknown object fields in any frame are ignored. Test:
`all_frame_and_reply_types_ignore_unknown_fields`.

3.4. An unknown frame `type` is skipped by the reader, and its `seq`, when it
is a valid unsigned integer, still advances the resume cursor. A known `type`
with malformed fields is an error, never treated as unknown. Tests:
`protocol_reader_skips_future_types_and_reads_resume_frames`,
`tolerant_decoder_uses_supported_tags_and_preserves_future_cursors`,
`malformed_known_tags_and_invalid_unknown_sequences_still_fail`.

## 4. Outcomes

A job's `terminal` record has an `outcome` object discriminated by `type`. The
vocabulary is closed in this version; a new kind decodes as unknown.

| `outcome.type` | Fields | Meaning |
| --- | --- | --- |
| `exit` | `code` (i32) | The command exited on Linux. |
| `windows_exit` | `code` (u32) | The command exited on Windows; see [windows-jobs.md](windows-jobs.md#6-exit-status). |
| `signal` | `signal` | A signal killed the command. |
| `cancelled` | | Cancelled before it started. |
| `refused_before_start` | `reason` | Refused; the command did not start (section 5). |
| `outcome_unknown` | | The command may have run; its result is lost. |
| `history_expired` | | The job's record is past retention. Says nothing about whether it ran. |
| any other | | Unknown: grade it as `outcome_unknown`. Test: `unknown_outcome_does_not_claim_a_before_start_proof`. |

The record also carries:

- `ran`: `"remote"` or `"none"`; `null` only for `history_expired`. An unknown
  value must never be read as `"none"`. Test: `unknown_ran_is_not_a_guarantee_of_no_execution`.
- `killed`: `"deadline"` or `"cancel"` when the runner killed a running command;
  omitted otherwise. A command that ended by itself never gets `"deadline"`, even
  if its time limit passes while its results are still being collected. Unknown
  values are kept. Tests: `unknown_killed_reason_is_retained`,
  `a_time_limit_that_passes_while_files_are_collected_does_not_mark_the_job`
  (`crates/motor-runner/src/tests/return_paths.rs`).
- `tree_hash` (null before hashing or after expiry) and `workspace_changes`
  (an array only when `ran` is `"remote"`; an empty array means no changes).
  Both are always present, explicitly null when unavailable. `workspace_changes`
  is null when the runner could not look, for example because the scan failed,
  the guest stopped before sending its list, or a restart lost the job.
  Tests: `outcome_vectors_pin_before_start_proofs_and_nullability`,
  `change_collection_failure_still_persists_terminal_and_releases_owner`
  (`crates/motor-runner/src/tests/started.rs`).
  On both Linux and Windows, each `workspace_changes` entry is a path relative
  to the job's checkout root (the workspace key), with `/` separators and no
  leading `/`, for example `sub/b.txt`. Paths outside the checkout root, such
  as files in sibling checkouts, are not listed. Linux reports `git status`
  entries (a rename lists only its destination; untracked files are
  included). Windows reports the names of files and links added, changed or
  deleted in the guest, including on jobs that request returned files. It does
  not copy their contents unless requested separately. The runner converts the
  guest's `C:\m` paths to this form. Test:
  `windows_backend_reports_workspace_changes_relative_to_checkout_root`
  (`crates/motor-runner/src/tests/windows_backend.rs`).
  On Linux and macOS, a regular file from the caller's uncommitted inputs
  whose current size is greater than 64 MiB is compared by raw Git blob ID,
  not by applying Git's clean filters or line-ending conversions. To omit it
  from the list, the runner must read its declared length and reach EOF, and
  its raw blob ID and executable bit must match the snapshot. An unreadable
  file or one whose raw content differs from the stored blob is reported as
  changed, even if a Git conversion would make the content match. The runner
  charges the declared size of each attempted large comparison against a
  2 GiB budget per scan, even if the comparison fails. A file that exactly
  fits the remaining budget can be compared; the first file that does not
  fit and all remaining large inputs are reported as changed without reading
  their contents for the comparison. Files at or below 64 MiB are not charged
  to this budget and keep their usual Git conversion behavior.
  Tests: `workspace_changes_omit_unchanged_large_snapshot_file`,
  `workspace_changes_compare_macos_staging_with_the_callers_snapshot`,
  `large_file_budget_allows_exact_fit_and_stops_after_first_nonfit` and
  `large_comparison_matches_git_sha256_and_requires_declared_length_and_eof`.
- Optional `pipestatus`: the exit code of each part of the command's last
  pipeline, in order, as 2 to 64 integers from 0 to 255. `outcome` holds only
  what bash reports, the code of the last part, so `false | cat` is
  `exit` with `code` 0 and `pipestatus` `[1, 0]`. The runner reports it only when
  the command's text contains a `|` and a pipeline was the last thing its shell
  ran. It is omitted when another command follows the pipeline, when the command
  calls `exec` or sets its own EXIT trap, when the runner stopped the job or a
  signal killed the command, when the record would be too big for its frame, and
  by runners and guest images that don't record it. An absent field therefore
  never means that every part passed. The job's own shell writes the codes, so a
  job can forge them just like its output: show them to people, and never let
  them decide an outcome, a retry or a charge. How each platform records them is
  in [job-isolation.md](job-isolation.md#4-processes) (4.5.1). Tests:
  `a_recorded_pipeline_is_reported_and_changes_nothing_else`,
  `a_missing_or_hostile_record_reports_nothing`,
  `a_command_the_runner_stopped_or_that_died_by_signal_has_no_report`
  (`crates/motor-runner/src/tests/pipestatus.rs`),
  `pipeline_exit_codes_are_dropped_only_when_the_record_is_too_big`
  (`crates/motor-runner/src/terminal_record.rs`).
- Optional `refusal_detail` (at most 1024 bytes, for display, never for parsing)
  and `retry_after_ms`.

Git bundle-fetch failures retain bounded stderr context from both ends (up to
8 KiB each), including bytes still queued when Git exits. The runner redacts
that context before fitting both its head and tail into the 1024-byte refusal
detail. Long progress output therefore does not displace Git's final `fatal:`
line. Test: `failed_fetch_drains_stderr_and_keeps_final_error_in_refusal_detail`
(`crates/motor-runner/src/workspace/transfer.rs`).

Main and sibling bundle imports take a per-mirror lock across initialization
and Git fetch. Background mirror repacking takes the same lock. The runner
does not hold its global job-state lock during these operations, and different
repository mirrors can fetch in parallel. Tests:
`concurrent_fetches_into_one_mirror_all_succeed_under_its_lock` and
`different_repository_fetches_make_progress_in_parallel`
(`crates/motor-runner/src/workspace/fetch_tests.rs`).

## 5. Refusals and the no-start proof

5.1. Only `refused_before_start` proves that the command did not start. Every
other outcome, including `outcome_unknown`, `history_expired` and an unknown
kind, must be treated as "may have run": never re-run the command
automatically. Tests: `outcome_vectors_pin_before_start_proofs_and_nullability`,
`expired_history_never_becomes_before_start_refusal`
(`crates/motor-module/tests/it/recovery.rs`).

5.2. Any reason inside `refused_before_start`, including one this version does
not know, still proves no start. Test: `unknown_refusal_retains_the_before_start_arm`.

5.3. The typed reasons, with their wire strings:

| Reason | Produced when |
| --- | --- |
| `unreachable` | `ck-motor` could not reach the runner or complete `hello`. |
| `runner_version_mismatch` | `hello` versions differ. |
| `snapshot_failed` | Capture failed or the untracked-size cap was exceeded; see [snapshot-contents.md](snapshot-contents.md). |
| `workspace_key_rejected` | The workspace, repository or `cwd` paths are invalid. |
| `runner_full` | The queue is full, the vCPU claim cannot fit the host, or the Windows VM slot is busy. |
| `runner_draining` | The runner is draining. |
| `runner_disk_full` | Free disk space is below the floor. |
| `queue_wait_exceeded` | The job's queue-wait budget ran out while it waited for a free machine, at the broker or in a machine's queue. |
| `transfer_interrupted` | The upload was cut before the runner had every bundle, or an upload or fetch stalled. |
| `tree_hash_mismatch` | The runner's checkout does not match the snapshot's tree hash. The diagnostic detail names its computed tree and at most five differing paths, with a count of the rest (or says the caller tree cannot be compared). |
| `bundle_rejected` | A bundle failed verification or fetch. |
| `workspace_setup_failed` | Workspace setup or isolated-job launch failed, or persistence/output setup failed before the execution gate opened. |
| `network_unsupported` | Outbound network was requested and is not available. |
| `platform_unsupported` | The requested platform is not served. |
| `lost_to_restart` | Runner recovery lost an unstarted admission. |
| `request_rejected` | The operation or parameters are not permitted: Windows Prepare or a direct run without an allowed timeout. |
| `runner_authentication_failed` | Authentication to the broker or runner failed. |

5.4. The reason is a stable tag; human diagnostics belong in `refusal_detail`,
not in the reason string. A queue-wait refusal uses `queue_wait_exceeded`. A
runner's queue-wait refusal reports `waiting_on`, permit holders and other
scheduler context in the detail.
A setup refusal uses `workspace_setup_failed` and puts the setup step and error
in the detail. Details are bounded and redacted as in rule 4; do not parse them
for policy. Tests: `queue_wait_refusal_names_permit_holders_and_their_start_time`,
`workspace_setup_refusal_preserves_step_and_error_in_fallback_terminal`,
`setup_refusal_detail_is_bounded_redacted_and_not_part_of_the_reason`,
`oldest_production_client_keeps_typed_queue_and_setup_refusal_details`.

When ck-motor recovers a hosted job whose `Run` was sent before the restart and
the host reports an interrupted upload before the command started, ck-motor
reports `lost_to_restart` to the caller without changing the host's terminal.

A hosted job whose upload is cut while ck-motor keeps running can return to the
placement wait instead of ending `transfer_interrupted`; see rule 7.4.

Several diagnostic codes share an existing typed reason:

| Code retained in detail | Typed wire reason | Produced when |
| --- | --- | --- |
| `transfer_stalled` | `transfer_interrupted` | An upload or fetch made no progress for 60 seconds, or a client withdrew an incomplete transfer with the private stalled-transfer marker. |
| `start_not_persisted` | `workspace_setup_failed` | Start persistence failed while the execution gate was still closed. |
| `output_unavailable` | `workspace_setup_failed` | Output handles could not be acquired while the execution gate was still closed. |
| `prepare_unsupported` | `request_rejected` | The Windows instance does not support Prepare. |
| `direct_timeout_refused` | `request_rejected` | A direct run omitted its timeout or exceeded the configured cap. |

These mappings do not add retry hints. A private `withdraw` request with the
`transfer_stalled` marker can withdraw a pending job only while it is still
AwaitingBundles; its resulting terminal uses `transfer_interrupted`. A queue
withdrawal instead requires a queued job whose queue-wait limit has expired.
A release failure that may have opened the gate remains `outcome_unknown`, never a
before-start refusal. Tests: `upload_stall_bound_ignores_heartbeats_and_empty_chunks`,
`fetch_timeout_refusal_is_typed_and_keeps_the_stall_code`,
`stalled_withdrawal_keeps_private_intent_and_typed_terminal`,
`started_write_failure_stops_and_reaps_unreleased_execution`,
`output_handle_failure_stops_and_reaps_unreleased_execution`,
`partial_release_failure_stops_and_reaps_without_no_start_claim`.

Records from before the switch to broker-only placement may still contain
`runner_authentication_failed` with one of these detail codes:
`runner_credential_unavailable`,
`runner_credential_missing`, `runner_credential_grant_refused`,
`runner_agent_start_failed`, `runner_agent_stopped`, `runner_ssh_config_invalid`,
`runner_sign_invalid_response`, `runner_sign_missing`,
`runner_sign_grant_refused` and `runner_sign_unavailable`. Old records with
`runner_sign_unavailable` or `runner_sign_invalid_response` may also contain
`retry_after_ms`.

Request rejection retains the specific code and explanation in detail; callers
should correct or avoid the request rather than retrying it unchanged. The
Prepare admission helper also uses `prepare_unsupported` when its preceding
ownership check fails; this existing classification does not grant permission
or bypass that check. Tests:
`windows_prepare_is_refused_before_validation_reservation_or_filesystem_work`,
`direct_runs_need_a_timeout_within_the_cap_and_aft_runs_do_not`.

The three reasons added in types version 0.2.8 decode as `Unknown(tag)` in the
pinned 0.2.7 client, which keeps detail and the before-start outcome. Test:
`oldest_production_client_decodes_new_refusal_tags_as_unknown_with_detail`.
The tag `lost_to_restart` alone is not a no-start proof; use the outcome arm as
in rules 5.1 and 5.2. No new retry hints accompany these mappings.

Older runners can still send reason strings such as `queue_wait_exceeded: ...`
or `workspace_setup_failed: step: error`, or use the specific cause codes
`transfer_stalled`, `start_not_persisted` and
`output_unavailable` as reasons. Decoders preserve these as unknown reasons
rather than rejecting them. Do not match their human-text prefixes for execution
or retry decisions. Test:
`unknown_refusal_retains_the_before_start_arm`.

`execution_ended`, when present and `true`, proves that no process of the job
remains. The runner sets it after reading a real exit status, confirming the
unit is inactive, or proving the job never started (including before-start
cancellation and refusal). On a server that gives each job its own VM, the host
sets it on an `outcome_unknown` terminal once that VM is gone; test:
`delayed_exit_after_delivered_channel_failure_commits_terminal_for_live_and_attach`. It does not imply success or a known exit code:
an `outcome_unknown` terminal can carry it. Absent or `false` means execution
has not been proven ended and the job may still be running. Restart loss,
uncertain monitoring or VM state, and execution-gate release failures do not
by themselves establish this proof. False is omitted for older clients.
Tests: `execution_ended_wire_real_status`,
`execution_ended_wire_before_start`, `execution_ended_wire_unknown_monitor`,
`cancelled_exited_unit_without_real_status_still_finalizes`.

5.5. `retry_after_ms` is a hint that a refusal is transient: how long a caller
should wait before asking again, never shorter than the caller's own remaining
budget allows. A started job's terminal never carries one. Runner retry hints
are:

- `runner_draining`, on the private `refusal` frame: the time left to the drain
  deadline. Test: `drain_retry_hint_is_bounded_by_the_deadline_on_the_private_frame`.
- `queue_wait_exceeded`, on the runner's terminal record: the recent runner
  queue wait, in the rules 5.6 gives.

A `queue_wait_exceeded` refusal during hosted placement can carry a capacity
retry hint instead of a runner queue estimate.

Disk-full refusals carry no hint, because nothing re-probes on a schedule.
Test: `retry_hint_is_removed_from_started_job_terminal`.

5.6. A queue-wait refusal from the runner (`refused_before_start`, reason
`queue_wait_exceeded`) carries `retry_after_ms` when — and only when — the job
was waiting for something another job's completion frees: enough free permits
(`waiting_on=permits`), a running job's workspace (`workspace owner`), a queued
job ahead of it in a workspace whose files overlap (`queued workspace job`), or
the job that checks this directory out as a sibling instead (`sibling user of
this checkout`). The value is the median of the queue waits of the jobs the
runner started in the last hour (`health.queue_wait_1h.p50_ms`), clamped to
1000–60000 ms. The floor keeps a caller from retrying before even a job whose
start failed once would be retried; the ceiling is the runner's own longest
start backoff, so a caller's deadline is never spent on a hint longer than the
runner's experience of the queue.

The runner sets this hint, because only it knows the phase a job was waiting
in; `ck-motor` passes the hint through as the runner set it. A deployment that
wants existing jobs to start carrying it therefore ships a new runner, not a
new `ck-motor`: until the runner is upgraded, capacity refusals keep arriving
without a hint.

No hint accompanies a refusal that waiting cannot clear:

| Refusal | Hint |
| --- | --- |
| `queue_wait_exceeded` with `waiting_on=demand exceeds capacity` (the job asks for more permits than the runner can ever grant) | Absent. |
| Any other `queue_wait_exceeded` phase (behind a gate job, an older job, an upload, workspace setup) | Absent: no wait is known to end it. |
| `queue_wait_exceeded` when no job started in the last hour | Absent: there is no recent wait to report, and zero would read as "retry at once". |
| A spill withdrawal (`withdraw {spill: true}` handed to hosted capacity, detail `spill_withdrawal: `) | Absent: the caller is never refused, so it never sees the record. |
| Every other reason (disk full, draining's queued-job refusal, lost to restart, request rejected, platform or network unsupported) | Absent. |

Older clients already know the field (it has carried signing and drain hints),
so they read it as written and ignore it for reasons they do not act on. Tests:
`capacity_refusal_carries_the_recent_median_queue_wait_as_its_retry_hint`,
`capacity_retry_hint_is_clamped_to_its_bounds`,
`impossible_demand_refusal_carries_no_retry_hint`,
`capacity_refusal_without_recent_starts_carries_no_retry_hint`,
`spill_withdrawal_carries_no_retry_hint`
(`crates/motor-runner/src/tests.rs`), and the old-client check
`oldest_production_client_keeps_typed_queue_and_setup_refusal_details`
(`python3 scripts/mixed-version.py`).

## 6. Sequence numbers, started and output

6.1. Records on a job's stream (`started`, `output`, and unknown sequenced
records) share one increasing `seq`. When the client negotiated `started`, the
`started` record is `seq` 0 and output begins at 1. Test:
`started_vectors_share_output_sequence_and_replay_boundaries`.

6.2. `started` is sent once, after setup, when the job takes capacity, before
any output. A job refused before start never has one. The command's `timeout`
runs from this moment. Tests: `started_is_recorded_only_after_setup_with_capacity_wait`,
`live_started_frame_is_sent_once_before_output`,
`refused_before_start_has_no_started_record` (`crates/motor-runner/src/tests/started.rs`).

6.3. A client that did not negotiate `started` receives no `started` records,
and every sequence number is shifted down by one, so its output still counts
contiguously from 0. Tests: `legacy_replay_projects_cursors_and_real_truncation_but_not_terminal`,
`legacy_replay_is_identity_for_refused_and_pre_started_records`.

6.4. `ck-motor` never infers a start from heartbeats when the runner did not
send `started`. Test: `new_ck_motor_old_runner_does_not_guess_started_from_heartbeats`.

6.5. `output` carries `stream` (`stdout` or `stderr`; unknown names keep their
bytes and `seq`) and raw bytes. Test: `unknown_output_stream_preserves_raw_bytes_and_sequence`.

## 7. Attach, replay and reattach

7.1. `attach {job_id, from_seq}` replays retained records with `seq >= from_seq`,
then follows the live stream until `terminal`. Replay is inclusive and
contiguous; `terminal` comes only after every earlier record. Tests:
`replay_pages_keep_inclusive_contiguous_cursors_and_defer_terminal`
(`crates/motor-runner/src/tests/monitoring.rs`),
`started_replay_is_inclusive_durable_and_not_repeated`.

7.2. When `ck-motor` loses its connection, it reattaches from one past the last
`seq` it delivered, so the caller sees each record once. An unknown record's
`seq` counts; a malformed reply does not move the cursor. Tests:
`replay_cursor_resumes_at_eight_and_independent_attach_is_inclusive`,
`unknown_record_seq_advances_reattach_cursor_before_next_known_output`,
`malformed_resume_reply_does_not_advance_reattach_cursor`,
`started_advances_reconnect_cursor_and_duplicates_are_ignored`.

On a host that runs one VM per job, a reattach that passes the challenge
replaces any older Attach connection for the same job, so a connection the
client already lost never blocks it. The new connection replays from the cursor
it asks for.

The same holds for a job that has ended: if the connection is lost while its
output is replayed, `ck-motor` connects again and goes on after the last record.
It reports `history_expired` only if the broker or the server says that the record
is gone. If nothing new arrives for ten minutes, the attach ends with an error that
names the job's exit code and says that the server can't be reached and that the
output may still be there. For `ck motor`, this error has the code
`motor_output_unavailable`, and one `progress` record says at the start that the
server can't be reached and that `ck-motor` goes on trying. Other callers get
`exec_remote_error` as before, and no such record. Tests:
`hosted_finished_replay_continues_after_a_lost_connection`,
`hosted_finished_replay_waits_for_a_broker_that_cannot_be_reached`,
`hosted_finished_replay_says_at_the_end_that_the_server_is_out_of_reach`,
`output_out_of_reach_has_a_code_of_its_own`,
`output_out_of_reach_is_said_once_and_without_doubt_about_the_job`.

7.3. When retained output has been evicted, the first replayed `output` carries
`truncated_before_seq`, the sequence number before which records were dropped,
instead of replay silently skipping them. Test:
`legacy_replay_projects_cursors_and_real_truncation_but_not_terminal`.

Linux and macOS report an optional `executable` field on each successful file
in `return_result` and `return_manifest`: `true` if any execute bit was set and
`false` otherwise. Failed entries omit the field. A runner that doesn't report
the bit (Windows, or an older runner) leaves files as before. On macOS, files
returned from the build folder (`target/`) don't report the bit yet and are
left as before. When the bit is reported, paths with a `.git` component
(`.git` in any letter case) stay non-executable. See
[Direct runs](module.md#direct-runs) for local write modes.

7.3a. Returned-file chunks are kept for one hour after the job ends, then
dropped. After that, a replay sends the last `output`, then the
`return_manifest` with no `return_chunk` records in between, and every file that
had been returned now reads `failed` with cause `expired`. This is the one gap
that replay leaves on purpose. Its size equals the sum of the per-file `chunks`
counts in that manifest. A reader that checks sequence numbers must accept a
gap before a manifest only when it matches that sum exactly, and must refuse
any other gap. The shared types' `ReturnAssembler::finish_expired_replay`
applies this rule. Chunks never expire before the replay holds its terminal, so
no gap can open while chunks are still arriving. A host that runs one VM per job
also keeps them for a connection that began to read the replay in time, until it
ends or a second hour has passed; then it closes that connection rather than
sending a manifest that does not match the chunks already sent. Tests:
`return_chunked_replay_after_one_hour_skips_chunks_and_leaves_a_seq_gap`,
`cli_return_expired_replay_checks_counts_against_gap_with_or_without_output`,
`chunks_expire_only_after_the_terminal_so_replay_stays_contiguous`,
`returned_files_that_expire_while_they_are_read_arrive_whole_or_not_at_all`,
`backlog_terminal_on_lifecycle_reconnect_keeps_streaming_chunks_contiguous`,
`backlog_terminal_after_host_restart_keeps_streaming_chunks_contiguous`.

7.3b. A Linux runner that cannot save output from a job's logs tries once
after the command ends to copy the unread part of each log. It starts at the
last committed source offset. This does not run the command again. Missing
output has no sequence number and does not change the command's exit code.
Check the prefix of `terminal.refusal_detail`, including on a successful exit:

- `rule=disk_full; output_incomplete=true;` means the disk filled up and the
  runner could not save all the output.
- `rule=disk_full;` without that marker means the disk filled up. Files and
  output may be incomplete even if the runner saved everything it could read.
- `rule=output_incomplete;` reports missing output without a disk-full report.

The rest of the detail is diagnostic text. Older runners can report a full
disk without indicating whether output is missing. Tests:
`stopped_unit_recovers_only_the_uncommitted_suffix_after_an_index_failure`,
`stopped_unit_persists_missing_output_even_on_exit_zero`.

7.4. Once `ck-motor` has attempted to send `run`, it resubmits the command only
when the runner proves that it never started, and it never invents a
before-start outcome. If the acknowledgement is lost, it
attaches to the same job ID to learn what happened. Tests:
`lost_upload_a_before_runner_reads_run`, `lost_upload_b_after_accepted`,
`lost_upload_c_midway_second_bundle`, `lost_upload_d_first_verified_second_held`
(each ends as `transfer_interrupted` with `ran: none` and runs nothing; a
replayed `run` returns the same terminal), `lost_upload_e_after_last_byte_runs_once`.

A hosted job whose runner reports `transfer_interrupted` with `ran: none` goes
back to the queue under the same job ID, at most twice, unless the caller
cancelled it or its queue-wait budget has run out. Each attempt sends a new
`run` under a new booking, so no runner sees a job ID twice. The caller's stream
carries one `accepted`; `placement_wait` progress can follow it, and
`queue_wait` progress resumes after the new admission. Tests:
`cut_upload_is_rebooked_in_place_and_accepted_once`,
`third_cut_upload_delivers_the_runners_refusal`,
`cut_upload_without_proof_is_not_resubmitted`. See
[Direct runs](module.md#direct-runs) for the full rule.

A job also goes back to the queue when its overflow sandbox can't be reached
before `run` is sent. `ck-motor` settles that booking as `lost`, which retires
the sandbox, and makes a new booking. After three bookings the job is refused as
`hosted_connect_failed`. Test:
`an_unreachable_sandbox_is_settled_and_the_job_gets_another_machine`.

7.5. A caller that disconnects detaches; the job keeps running and its history
stays retrievable for 24 hours. Test: `cancelled_request_detaches_and_the_job_keeps_running`
(`crates/motor-module/tests/it/detach.rs`).

7.6. On the hosted path, `motor-host` keeps a job connection open after the
job ends until it has relayed every record through `terminal` and
`hosted_terminal`, however slowly the client reads. It then ends its side
gracefully (TLS close_notify, then TCP FIN after the queued data) and keeps
reading and discarding the client's heartbeats until the client closes, for at
most two minutes (`CLIENT_DRAIN_DEADLINE`). Dropping the socket instead, with a
heartbeat unread or arriving after the drop, made the kernel reset the
connection and discard the frames still in flight. The host records the terminal
as delivered, which queues its usage report at once, only when the client closes
its side within that bound (a TLS close without close_notify counts); otherwise
the report is queued when the 60-second delivery grace after the job's end
expires. Billed
time is measured from the runner's start and end events, so the drain never
changes it. Tests:
`slow_client_heartbeating_past_job_end_receives_every_frame_through_the_terminal`,
`host_never_resets_a_client_with_unread_data_at_lease_end`,
`a_client_that_never_closes_is_released_at_the_drain_deadline_without_delivery`
(`crates/motor-host/tests/it/transport.rs`).

7.7. The guest runner closes a job stream as soon as it has written the
terminal, without reading the client's later heartbeats. A slow client can
still be far behind at that point, with the job's last output and the terminal
queued between the runner and `motor-host`. When forwarding client bytes to the
runner fails because the runner closed its end (broken pipe, reset or not
connected), `motor-host` logs `guest_input_closed`, stops forwarding and
discards further client input, and keeps relaying the runner's frames until
the runner's stream ends. The relay ends there, not at the failed write, so
the client still receives everything the runner wrote. Tests:
`slow_client_receives_every_frame_after_the_runner_closes_its_job_stream`
(`crates/motor-host/tests/it/transport.rs`) and, end to end through ck-motor's
hosted channel and the real guest runner,
`a_slow_hosted_client_receives_every_frame_after_the_tenant_runner_closes_its_job_stream`
(`crates/motor-module/src/hosted/relay_close_tests.rs`).

7.6. Progress records are display-only, have no `seq` and are not replayed. The
runner sends none: `ck-motor` makes them, some from the queue status in the
runner's heartbeats. `ck-motor` alone knows when it finished copying the job's
files, so it adds `inputs_captured_at_ms` to every progress record from then on;
no frame carries the time and a runner needs no change for it. An older caller
ignores the field. An attach to an unfinished job starts with one such record.
Test:
`the_copy_is_announced_before_timed_progress_and_repeated_on_every_later_record`.
See [module.md](module.md) for when it is sent and
[snapshot-contents.md](snapshot-contents.md#5-consistency) for what it allows.

## 8. Queue wait and withdrawal

8.1. `heartbeat.queue_wait_ms` is present only while the job is queued,
measured from when its bundles were verified and pinned. It counts time waiting
for capacity or another shared scheduler blocker, but excludes time when the
only blocker is a running or setting-up job that holds the job's own checkout
(an earlier job owning the same workspace, or a job in another workspace that
checks this directory out in place as a sibling), and time when the
job is held back only for an earlier queued job whose main workspace overlaps
one of this job's sibling checkout paths (both use the same host directory). The runner resumes
the clock if another blocker appears. Upload, fetch, setup and execution are
excluded. Cancellation still removes a queued job, and the request's execution
timeout starts when its command starts. The `queue_wait_ms` in `started` and in
the terminal record is this same counted wait, so a job that waited only behind
its own workspace reports 0. `job_status_reply.waiting_on` reports the
current blocker of a job waiting to start, and is absent for a job that is
not: `workspace owner` (a job in this same workspace),
`sibling user of this checkout` (a job in another workspace that uses this
directory as a sibling; the refusal detail then names those jobs and their
workspaces in `sibling_users=[...]`), `queued workspace job`, `permits`, or,
for a job that would fit but waits behind a queue head that waits for free
permits, `gate job ahead` or
`older job ahead needs more free permits`. It is the same label a queue-wait
refusal detail gives as `waiting_on=`. The clock runs while a job waits for
permits or behind such a head, so a spill-watched job in either wait spills
once its heartbeat wait reaches the spill wait; it pauses while only the job's
own workspace owner or a sibling user of its checkout holds it, so such a job
does not spill.
The value is free text, so clients show an unknown value as is. A plain
heartbeat never authorizes withdrawal. Tests:
`queue_heartbeats_are_additive_in_both_upgrade_orders`
(`crates/motor-protocol/tests/it/contract.rs`),
`only_observed_permit_wait_can_withdraw_not_elapsed_acceptance`,
`capacity_waits_behind_a_queue_head_spill_after_the_spill_wait`,
`checkout_waits_never_spill` (`crates/motor-module/src/queue_tests.rs`),
`job_status_names_a_gate_job_ahead_as_the_reason` and
`only_capacity_waits_run_the_queue_clock_a_spill_watches`
(`crates/motor-runner/src/tests/gate_priority.rs`).

On runners whose `hello` advertises `queue_move`, `heartbeat.queue_status.jobs_ahead`
reports how many queued jobs the runner will try to start before this job, in
dispatch order. Zero means the job is next. An omitted field means the position
is unknown, not zero. A heartbeat without queue status leaves the last reported
position intact; the runner can omit unchanged queue status for up to 60 seconds.
Tests: `queue_move_heartbeats_report_dispatch_order`,
`heartbeats_omit_queue_order_without_queue_move_capability`, and
`queue_heartbeat_position_is_additive_in_both_upgrade_orders`.

`heartbeat.setup` is present while the runner prepares the job's checkout, from
the moment the job got its machine until the runner launches its command. It
holds `step`, the current step in words for a person, and `elapsed_ms`, the time
the whole preparation has taken so far. The steps are `copying files`,
`restoring access`, `snapshotting sibling checkouts`, `installing packages` and
`fetching crates`; a later runner may name others, so clients show the text as
it is. The queue status still says `queued` with `workspace setup` meanwhile. A
heartbeat without `setup` leaves the last reported step intact, and `started`
ends it. Older runners omit the field and older clients ignore it. Tests:
`setup_progress_is_additive_in_both_upgrade_orders`,
`hosted_setup_heartbeats_reach_the_caller_as_prepare_progress`, and
`runner_queue_heartbeat_reaches_caller_before_records_without_entering_replay`.

8.2. `withdraw {job_id}` with no reason asks to withdraw a job past its
queue-wait limit; `reason: "transfer_stalled"` withdraws a job whose upload
stalled, only before dispatch. The `withdraw_reply` is authoritative:
`withdrawn` means the job ended `refused_before_start`; `started` means it was
already running or not eligible, and the client follows it. Test:
`zero_queue_wait_withdraws_and_cancel_is_idempotent`.

On runners whose `hello` advertises `queue_move`, `withdraw` with reason
`queue_move` may remove the queued job at the front of dispatch order before
its deadline. The runner checks that the job is still at the front and has not
been picked to start. `withdrawn` confirms the runner retained a
`refused_before_start` terminal with the same reason and `ran: none`. Otherwise
there is no move. A `withdraw` without that reason is a deadline or upload-stall
withdrawal. Test: `queue_move_withdraws_only_the_dispatch_head`.

## 9. Cancel

9.1. `cancel {job_id}` is durable and idempotent; the reply acknowledges the
request, and the terminal record arrives on the job's stream. Cancelling an
unknown ID records a tombstone. Cancellation requested before the runner has
seen the job survives a `ck-motor` restart. Tests:
`zero_queue_wait_withdraws_and_cancel_is_idempotent`,
`cancel_before_seen_survives_module_restart_and_attach_cancel`,
`cancel_while_second_bundle_is_held_preserves_cancelled_tombstone`.

9.2. The runner's cancel takes the job's output log ahead of output commits
that have not started, so a job printing faster than the runner can commit
its output does not hold back the unit stop. Test:
`cancel_takes_the_job_log_ahead_of_the_next_output_commit`.

9.3. While `exec.cancel` delivers a build-server cancel on its own
connection, the job's stream keeps its connection: it sends no second cancel
and does not reattach, so the terminal arrives without a reconnect. Test:
`job_stream_keeps_its_connection_while_cancel_is_delivered`.

9.4. Both sides log each cancel step at INFO with the job ID. `ck-motor` logs
the elapsed milliseconds from the caller's request to the runner's
acknowledgement. The runner logs the elapsed milliseconds from the cancel
frame to the unit stop; for a killed job it then logs each step from the
unit's exit to the terminal, with the time since finishing began and since
the kill was recorded, and when the terminal frame is written to the client.

## 10. Compatibility

10.1. Every addition in this version is optional and omitted at its default,
so old and new peers interoperate in both directions. Tests:
`optional_queue_and_retry_fields_work_in_both_upgrade_orders`,
`linux_run_without_platform_keeps_legacy_wire_bytes`,
`hello_empty_platforms_keep_both_legacy_wire_shapes`, and
`scripts/mixed-version.py`, which builds the client pinned in
`scripts/compat-client-revision` and runs it against the current runner and the
reverse. The reverse also checks that the current client sends no payload record
to the earlier runner.

10.2. The protocol corpus in `test-vectors/exec-remote-v1/` is checked byte for byte by `golden_vectors_are_complete_and_canonical`
and `sha256sums_covers_every_corpus_file`, and regenerated by
`python3 crates/motor-protocol/tests/generate_vectors.py`.
