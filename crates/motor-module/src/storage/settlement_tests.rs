use super::*;
use crate::hosted::RunDelivery;

#[test]
fn released_refusal_is_one_journal_write_for_the_current_booking_only() {
    use crate::hosted::{AdmissionBinding, AdmissionRelease};
    use std::sync::atomic::Ordering;

    let scratch = cortexkit_test_support::ScratchDir::new("released-run-refusal");
    let storage = Storage::open(&scratch).unwrap();
    let mut route = crate::HostedJobState {
        placement: Some(motor_lease::Placement {
            host: "first-runner".into(),
            vm: None,
        }),
        billing: crate::BillingStatus::Pending,
        ..Default::default()
    };
    route.mark_run_sent();
    let create = || {
        let id = Uuid::now_v7();
        storage.create(id, 60, None, None, false).unwrap();
        storage.hosted_route(id, route.clone()).unwrap();
        id
    };
    let refuse = |id| {
        TerminalRecord::new(
            id,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerDraining,
            },
            0,
            0,
            0,
        )
        .with_ran(Ran::None)
    };
    let record = |id, release| {
        storage
            .record_admission_refusal(
                &AdmissionBinding {
                    runner_id: id,
                    placement: route.placement.clone().unwrap(),
                    endpoint: None,
                    endpoint_spki_sha256: None,
                    prior_acceptance: None,
                },
                release,
                &refuse(id),
                "runner_draining",
            )
            .unwrap()
    };
    let refused = refuse(create());
    let before = storage.write_count.load(Ordering::SeqCst);
    assert!(record(refused.job_id, AdmissionRelease::Confirmed));
    assert_eq!(storage.write_count.load(Ordering::SeqCst), before + 1);

    let ended = create();
    let observed = TerminalRecord::new(ended, Outcome::Exit { code: 23 }, 0, 0, 0);
    storage.hosted_terminal(ended, observed.clone()).unwrap();
    assert!(!record(ended, AdmissionRelease::Confirmed));

    let moved = create();
    storage
        .hosted_update(moved, |hosted| {
            hosted.placement.as_mut().unwrap().host = "next-runner".into();
        })
        .unwrap();
    assert!(!record(moved, AdmissionRelease::AlreadyEnded));

    let admitted = create();
    storage
        .record_submission(
            admitted,
            crate::motor::submission_key::KeyRecord {
                principal: "reserved:test".into(),
                key: "caller:admission-0001".into(),
                digest: "digest".into(),
                run_sent: true,
                accepted: Some(motor_protocol::Accepted::new(admitted, 0)),
            },
        )
        .unwrap();
    assert!(!record(admitted, AdmissionRelease::Unconfirmed));
    drop(storage);

    let reopened = Storage::open(&scratch).unwrap();
    let job = reopened.job(refused.job_id).unwrap();
    assert_eq!(job.local_terminal.as_ref(), Some(&refused));
    assert!(job.hosted_complete());
    let hosted = job.hosted_route().unwrap();
    assert_eq!(hosted.terminal, Some(refused));
    assert!(hosted.finish_done);

    let job = reopened.job(ended).unwrap();
    assert!(job.local_terminal.is_none());
    let hosted = job.hosted_route().unwrap();
    assert_eq!(hosted.terminal, Some(observed));
    assert_eq!(hosted.billing, crate::BillingStatus::Pending);

    let job = reopened.job(moved).unwrap();
    assert!(job.local_terminal.is_none());
    let hosted = job.hosted_route().unwrap();
    assert!(!hosted.finish_done);
    assert!(hosted.terminal.is_none());

    let job = reopened.job(admitted).unwrap();
    assert!(job.local_terminal.is_none());
    assert!(job.hosted_route().unwrap().terminal.is_none());
    assert!(job.submission.unwrap().accepted.is_some());
}

#[test]
fn recovered_hosted_terminal_relabels_connection_loss_with_restart_evidence() {
    let scratch = cortexkit_test_support::ScratchDir::new("hosted-restart-refusal");
    let old = Storage::open(&scratch).unwrap();
    let mut cases = Vec::new();
    for (reason, detail, ran, relabel_if_unsent, relabel_if_sent) in [
        (
            RefusalReason::TransferInterrupted,
            "queued upload interrupted: Connection reset by peer (os error 104)",
            Ran::None,
            true,
            true,
        ),
        (
            RefusalReason::Unknown("internal_failure".into()),
            "execution ended before Run delivery",
            Ran::None,
            true,
            false,
        ),
        (
            RefusalReason::Unknown("internal_failure".into()),
            "a different server error",
            Ran::None,
            false,
            false,
        ),
        (
            RefusalReason::RunnerFull,
            "execution ended before Run delivery",
            Ran::None,
            false,
            false,
        ),
        (
            RefusalReason::TransferInterrupted,
            "inconsistent terminal: reports a run",
            Ran::Remote,
            false,
            false,
        ),
    ] {
        for marker in [Some(false), Some(true), None] {
            let id = Uuid::now_v7();
            old.create(id, 60, None, None, false).unwrap();
            let mut route = crate::HostedJobState::default();
            if marker == Some(true) {
                route.mark_run_sent();
            } else if marker.is_none() {
                let mut legacy = serde_json::to_value(&route).unwrap();
                legacy.as_object_mut().unwrap().remove("run_sent");
                route = serde_json::from_value(legacy).unwrap();
            }
            old.hosted_route(id, route).unwrap();
            let terminal = TerminalRecord::new(
                id,
                Outcome::RefusedBeforeStart {
                    reason: reason.clone(),
                },
                0,
                0,
                0,
            )
            .with_ran(ran.clone())
            .with_refusal_detail(detail);
            cases.push((id, terminal, marker, relabel_if_unsent, relabel_if_sent));
        }
    }
    let mut sent_live = None;
    for run_sent in [false, true] {
        let live = Uuid::now_v7();
        old.create(live, 60, None, None, false).unwrap();
        old.hosted_route(live, Default::default()).unwrap();
        if run_sent {
            old.run_sent(live, true).unwrap();
        }
        let mut terminal = cases[0].1.clone();
        terminal.job_id = live;
        old.hosted_terminal(live, terminal.clone()).unwrap();
        assert_eq!(
            old.job(live).unwrap().hosted.unwrap().terminal.as_ref(),
            Some(&terminal)
        );
        if run_sent {
            sent_live = Some(terminal);
        }
    }
    drop(old);

    let recovered = Storage::open(&scratch).unwrap();
    for (id, terminal, marker, relabel_if_unsent, relabel_if_sent) in cases {
        recovered.hosted_terminal(id, terminal.clone()).unwrap();
        let route = recovered.job(id).unwrap().hosted.unwrap();
        let mut expected = terminal.clone();
        let cut_upload = marker == Some(true) && relabel_if_sent;
        if cut_upload || (marker == Some(false) && relabel_if_unsent) {
            expected.outcome = Outcome::RefusedBeforeStart {
                reason: RefusalReason::LostToRestart,
            };
        }
        if cut_upload {
            expected.refusal_detail = Some("ck-motor restarted before this job's upload finished; the command never started: queued upload interrupted: Connection reset by peer (os error 104)".into());
        }
        assert_eq!(
            route.terminal.as_ref(),
            Some(&expected),
            "stored run_sent: {marker:?}"
        );
        assert_eq!(route.received_terminal(terminal, false), expected);
        assert_eq!(
            serde_json::to_value(&route).unwrap().get("run_sent"),
            marker.map(serde_json::Value::Bool).as_ref(),
        );
    }
    let terminal = sent_live.unwrap();
    let route = recovered.job(terminal.job_id).unwrap().hosted.unwrap();
    assert_eq!(route.received_terminal(terminal.clone(), false), terminal);
}

#[test]
fn an_upload_cut_by_a_cancel_is_stored_as_cancelled() {
    let scratch = cortexkit_test_support::ScratchDir::new("cancelled-upload");
    let mut storage = Storage::open(&scratch).unwrap();
    let create = |storage: &Storage| {
        let id = Uuid::now_v7();
        storage.create(id, 60, None, None, false).unwrap();
        storage.hosted_route(id, Default::default()).unwrap();
        storage.run_sent(id, true).unwrap();
        id
    };
    let cut = |id| {
        TerminalRecord::new(
            id,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::TransferInterrupted,
            },
            0,
            0,
            0,
        )
        .with_ran(Ran::None)
        .with_refusal_detail("the runner's detail")
    };
    let stored = |storage: &Storage, id| storage.job(id).unwrap().hosted.unwrap().terminal;
    for restarted in [false, true] {
        for acknowledged in [false, true] {
            let id = create(&storage);
            storage.cancel(id, true).unwrap();
            if acknowledged {
                storage.cancel_acknowledged_with_owner(id, true).unwrap();
            }
            if restarted {
                drop(storage);
                storage = Storage::open(&scratch).unwrap();
            }
            let job = storage.job(id).unwrap();
            assert!(!job.rebooks_cut_upload(&cut(id), now_ms()));
            storage.hosted_terminal(id, cut(id)).unwrap();
            let mut expected = cut(id);
            expected.outcome = Outcome::Cancelled;
            assert_eq!(stored(&storage, id), Some(expected.clone()));
            let route = storage.job(id).unwrap().hosted.unwrap();
            assert_eq!(route.hosted_code, None);
            assert_eq!(
                route.received_terminal(cut(id), false),
                expected,
                "a replay repeats the recorded result"
            );
        }
    }

    // A command that started, or that the runner does not rule out, keeps the
    // runner's own outcome.
    let id = create(&storage);
    storage.started(id, true, 1).unwrap();
    storage.cancel(id, true).unwrap();
    storage.hosted_terminal(id, cut(id)).unwrap();
    assert_eq!(stored(&storage, id), Some(cut(id)));
    let id = create(&storage);
    storage.cancel(id, true).unwrap();
    let mut unproven = cut(id);
    unproven.ran = None;
    storage.hosted_terminal(id, unproven.clone()).unwrap();
    assert_eq!(stored(&storage, id), Some(unproven));

    // A cancel that arrives after the job ended changes nothing.
    let id = create(&storage);
    storage.hosted_terminal(id, cut(id)).unwrap();
    storage.cancel(id, true).unwrap();
    storage.hosted_terminal(id, cut(id)).unwrap();
    assert_eq!(stored(&storage, id), Some(cut(id)));
    let route = storage.job(id).unwrap().hosted.unwrap();
    assert_eq!(route.received_terminal(cut(id), true), cut(id));
}

#[test]
fn reopen_restores_no_run_records_without_replacing_real_terminals() {
    for case in [
        "never_started",
        "run_sent",
        "spill",
        "local_terminal",
        "hosted_terminal",
        "remote_terminal",
        "local_unknown",
        "hosted_unknown",
        "hosted_history_expired",
        "remote_unknown",
        "hosted_refusal",
        "unsettled_unknown",
        "unsettled_history_expired",
        "unsettled_real_terminal",
        "unsettled",
        "run_sent_unknown",
    ] {
        let scratch = cortexkit_test_support::ScratchDir::new("hosted-settlement-terminal");
        let storage = Storage::open(&scratch).unwrap();
        let id = Uuid::now_v7();
        let outcome = match case {
            "local_unknown" | "hosted_unknown" | "remote_unknown" | "unsettled_unknown"
            | "run_sent_unknown" => Outcome::OutcomeUnknown,
            "hosted_history_expired" | "unsettled_history_expired" => Outcome::HistoryExpired,
            "hosted_refusal" => Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerFull,
            },
            _ => Outcome::Cancelled,
        };
        let existing = TerminalRecord::new(id, outcome, 0, 0, 0).with_ran(Ran::None);
        storage.create(id, 60, None, None, false).unwrap();
        storage.hosted_route(id, Default::default()).unwrap();
        storage
            .update(|s| {
                let job = Arc::make_mut(s.jobs.get_mut(&id).unwrap());
                let hosted = job.hosted.as_mut().unwrap();
                // An unfinished booking needs evidence that a lease was attempted.
                hosted.lease_attempted = case.starts_with("unsettled");
                hosted.finish_done = !hosted.lease_attempted;
                hosted.billing = crate::hosted::BillingStatus::Pending;
                match case {
                    "never_started" | "unsettled" => {}
                    "run_sent" => hosted.mark_run_sent(),
                    "spill" => job.build_server_job_id = Some(Uuid::now_v7()),
                    "local_terminal" | "local_unknown" => {
                        job.local_terminal = Some(existing.clone())
                    }
                    "hosted_terminal"
                    | "hosted_unknown"
                    | "hosted_history_expired"
                    | "hosted_refusal"
                    | "unsettled_unknown"
                    | "unsettled_history_expired"
                    | "unsettled_real_terminal" => hosted.terminal = Some(existing.clone()),
                    "remote_terminal" | "remote_unknown" => {
                        job.remote_terminal = Some(existing.clone())
                    }
                    "run_sent_unknown" => {
                        hosted.mark_run_sent();
                        hosted.terminal = Some(existing.clone());
                    }
                    _ => unreachable!(),
                }
            })
            .unwrap();
        let mut original = storage.job(id).unwrap();
        drop(storage);

        let storage = Storage::open(&scratch).unwrap();
        let job = storage.job(id).expect("settled job must survive restart");
        if matches!(
            case,
            "never_started"
                | "local_unknown"
                | "hosted_unknown"
                | "hosted_history_expired"
                | "remote_unknown"
                | "unsettled_unknown"
                | "unsettled_history_expired"
        ) {
            assert_eq!(
                job.hosted.as_ref().unwrap().finish_done,
                original.hosted.as_ref().unwrap().finish_done,
                "terminal repair must not skip broker settlement"
            );
            let terminal = job.local_terminal.as_ref().unwrap();
            assert_eq!(
                terminal.outcome,
                Outcome::RefusedBeforeStart {
                    reason: RefusalReason::LostToRestart
                }
            );
            assert_eq!(terminal.ran, Some(Ran::None));
            assert_eq!(
                job.hosted.as_ref().unwrap().billing,
                crate::hosted::BillingStatus::Unavailable
            );
            assert_eq!(
                job.hosted.as_ref().unwrap().terminal.as_ref(),
                Some(terminal)
            );
            assert!(job.hosted.as_ref().unwrap().hosted_no_fallback);
            if case == "remote_unknown" {
                assert_eq!(job.remote_terminal.as_ref(), Some(terminal));
            }
            let until = job.retain_until_ms.unwrap();
            assert!(until >= job.terminal_observed_at_ms.unwrap() + RETENTION_MS);
            assert!(job.terminal_delivered_at_ms.is_none());
            let mut state = storage.state.lock().unwrap().clone();
            state.prune(until - 1);
            assert!(state.jobs.contains_key(&id));
            state.prune(until);
            if !job.hosted.as_ref().unwrap().finish_done {
                assert!(
                    state.jobs.contains_key(&id),
                    "unsettled booking must survive terminal retention expiry"
                );
                Arc::make_mut(state.jobs.get_mut(&id).unwrap())
                    .hosted
                    .as_mut()
                    .unwrap()
                    .finish_done = true;
                state.prune(until);
            }
            assert!(
                !state.jobs.contains_key(&id),
                "undelivered tombstone is bounded"
            );
            drop(storage);
            let storage = Storage::open(&scratch).unwrap();
            let reopened = storage.job(id).unwrap();
            assert_eq!(reopened.local_terminal, job.local_terminal);
            assert_eq!(reopened.retain_until_ms, job.retain_until_ms);
        } else {
            let route = original.hosted.as_mut().unwrap();
            // Reopening retains the boolean and marks that it came from disk.
            route.run_delivery = match route.run_delivery {
                RunDelivery::Unsent => RunDelivery::RecoveredUnsent,
                RunDelivery::Sent => RunDelivery::RecoveredSent,
                saved => saved,
            };
            assert!(job == original, "startup must preserve {case}");
        }
    }
}

#[test]
fn settlement_terminal_preserves_existing_retention_and_is_idempotent() {
    let scratch = cortexkit_test_support::ScratchDir::new("hosted-settlement-retention");
    let storage = Storage::open(&scratch).unwrap();
    let id = Uuid::now_v7();
    storage.create(id, 60, None, None, false).unwrap();
    storage.hosted_route(id, Default::default()).unwrap();
    storage
        .update(|s| Arc::make_mut(s.jobs.get_mut(&id).unwrap()).retain_until_ms = Some(u64::MAX))
        .unwrap();
    assert!(storage.job(id).unwrap().local_terminal.is_none());
    storage
        .hosted_settlement_update(id, true, |s| s.finish_done = true)
        .unwrap();
    let job = storage.job(id).unwrap();
    assert!(job.hosted.as_ref().unwrap().finish_done);
    assert!(job.local_terminal.is_some());
    assert_eq!(job.retain_until_ms, Some(u64::MAX));
    let writes = storage
        .write_count
        .load(std::sync::atomic::Ordering::SeqCst);
    storage.record_hosted_settlement_terminal(id).unwrap();
    assert_eq!(
        storage
            .write_count
            .load(std::sync::atomic::Ordering::SeqCst),
        writes
    );
    assert!(storage.job(id).unwrap() == job);
}

#[test]
fn released_confirmation_rechecks_run_flag_and_excludes_archived_spills() {
    for case in ["never_started", "run_sent", "spill"] {
        let scratch = cortexkit_test_support::ScratchDir::new("hosted-release-confirmation");
        let storage = Storage::open(&scratch).unwrap();
        let id = Uuid::now_v7();
        storage.create(id, 60, None, None, false).unwrap();
        storage.hosted_route(id, Default::default()).unwrap();
        storage
            .update(|s| {
                let job = Arc::make_mut(s.jobs.get_mut(&id).unwrap());
                if case == "run_sent" {
                    job.hosted.as_mut().unwrap().mark_run_sent();
                } else if case == "spill" {
                    job.build_server_job_id = Some(Uuid::now_v7());
                }
            })
            .unwrap();
        let before = storage.job(id).unwrap();
        assert!(!before.hosted.as_ref().unwrap().finish_done);
        assert_eq!(
            storage.confirm_hosted_ended_before_run(id).unwrap(),
            case == "never_started"
        );
        let after = storage.job(id).unwrap();
        if case == "never_started" {
            assert!(after.hosted.as_ref().unwrap().finish_done);
            assert_eq!(after.local_terminal.unwrap().ran, Some(Ran::None));
        } else {
            assert!(after == before, "release must not change {case}");
        }
    }
}
