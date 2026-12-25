//! A Boat machine hands its checkout on to the next folder of the repository.
//!
//! Only root may move checkouts, and these tests run unprivileged: they call
//! the step behind the root check. Jobs run without a sandbox here, so a
//! symbolic link stands in for the fixed path that a sandbox would bind.
use super::super::boat_checkout::TakeOver;
use super::boat_disk::{boat_config, SchedulerFixtureBackend};
use super::*;
use std::os::unix::fs::MetadataExt;

const ACCOUNT: &str = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV";
const OTHER_ACCOUNT: &str = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAW";

fn config(f: &Fixture) -> Config {
    let mut config = boat_config(f, |_| Ok(63 << 30));
    config.manual_tick = false;
    config.disable_warm_builds = true;
    config.fixed_path_repositories = vec!["*".into()];
    // The options demand job isolation, which needs root and systemd.
    config.test_allow_unisolated_caller_roots = true;
    config
}

fn open(config: &Config) -> Runner {
    reopen_with(|| {
        Runner::open_with_backend(config.clone(), Box::new(SchedulerFixtureBackend::default()))
    })
}

fn lease(id: Uuid, account: &str) -> VerifiedLease {
    VerifiedLease {
        sub: account.into(),
        ..tenant::lease(id, LeasePurpose::Run)
    }
}

/// A job without siblings in the folder `name`.
fn job(f: &Fixture, name: &str, command: &str) -> (Run, Vec<Vec<u8>>) {
    let (mut request, mut bytes) = job_at(f, name, command);
    request.siblings.clear();
    request.bundles.truncate(1);
    bytes.truncate(1);
    (request, bytes)
}

fn take_over(runner: &Runner, request: &Run) {
    let mut inner = runner.core.inner.lock().unwrap();
    runner.take_over_checkout(&mut inner, request, Some(&lease(request.job_id, ACCOUNT)));
}

async fn run(f: &Fixture, runner: &Runner, request: &Run, bytes: &[Vec<u8>]) -> String {
    assert!(matches!(
        runner
            .accept_tenant(request.clone(), &lease(request.job_id, ACCOUNT))
            .unwrap(),
        Admission::Accepted(_)
    ));
    let spool = f.spool(runner, request, bytes);
    runner.fetch_run(request, &spool.directory, true).unwrap();
    until_with_diagnostics(
        || {
            let inner = runner.core.inner.lock().unwrap();
            inner.jobs[&request.job_id].terminal.is_some()
                && inner.finalizing.is_empty()
                && inner.dropping.is_empty()
        },
        || runner_diagnostics(runner),
    )
    .await;
    let output = job_output(runner, request.job_id);
    assert_eq!(
        terminal(runner, request.job_id).await.outcome,
        Outcome::Exit { code: 0 },
        "{output}"
    );
    output
}

fn save(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn compiled(output: &str) -> BTreeSet<String> {
    output
        .lines()
        .filter_map(|line| {
            // Cargo's progress on the other stream can end up before it on the line.
            let start = line.find("{\"reason\":")?;
            let value: serde_json::Value = serde_json::from_str(&line[start..]).ok()?;
            (value["reason"] == "compiler-artifact" && value["fresh"] == false)
                .then(|| value["target"]["name"].as_str().unwrap().to_owned())
        })
        .collect()
}

fn names<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
    names.map(str::to_owned).into()
}

#[tokio::test]
async fn the_next_folder_compiles_only_what_changed() {
    let f = Fixture::new();
    save(&f.main, ".gitignore", "/target/\n");
    save(
        &f.main,
        "Cargo.toml",
        "[workspace]\nmembers = [\"kept\", \"edited\"]\nresolver = \"2\"\n",
    );
    save(&f.main, "Cargo.lock", "version = 4\n\n[[package]]\nname = \"edited\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"kept\"\nversion = \"0.1.0\"\n");
    for name in ["kept", "edited"] {
        save(
            &f.main,
            &format!("{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
        save(&f.main, &format!("{name}/src/lib.rs"), "pub fn one() {}\n");
    }
    commit(&f.main, "first");
    let fixed = f.scratch.join("fixed");
    let build = format!(
        "ln -sfn \"$PWD\" '{0}' && CARGO_TARGET_DIR='{0}/target' cargo build --workspace --locked --offline --message-format=json --manifest-path '{0}/Cargo.toml'",
        fixed.display()
    );
    let runner = open(&config(&f));

    let (first, bytes) = job(&f, "first", &build);
    let output = run(&f, &runner, &first, &bytes).await;
    assert_eq!(compiled(&output), names(["edited", "kept"]), "{output}");
    let inode = fs::metadata(&first.workspace_key).unwrap().ino();

    let (second, bytes) = job(&f, "second", &build);
    take_over(&runner, &second);
    assert!(!Path::new(&first.workspace_key).exists());
    assert_eq!(fs::metadata(&second.workspace_key).unwrap().ino(), inode);
    let output = run(&f, &runner, &second, &bytes).await;
    assert!(compiled(&output).is_empty(), "{output}");

    // The older folder takes the checkout back the same way, now with an edit.
    save(&f.main, "edited/src/lib.rs", "pub fn two() {}\n");
    commit(&f.main, "second");
    let (third, bytes) = job(&f, "first", &build);
    take_over(&runner, &third);
    let output = run(&f, &runner, &third, &bytes).await;
    assert_eq!(compiled(&output), names(["edited"]), "{output}");
    assert_eq!(fs::metadata(&third.workspace_key).unwrap().ino(), inode);
    assert!(!Path::new(&second.workspace_key).exists());
}

/// What a finished job leaves behind is stored by its id. Neither a restart
/// nor the move of the checkout it ran in may change it.
#[tokio::test]
async fn an_older_folders_job_stays_readable_after_a_restart_and_the_move() {
    let f = Fixture::new();
    let config = config(&f);
    let runner = open(&config);
    let (mut first, bytes) = job(
        &f,
        "first",
        "printf printed; printf report > result.txt; mkdir -p target; printf warm > target/built",
    );
    first.return_paths = vec![format!("{}/result.txt", first.workspace_key)];
    first.return_max_bytes = RETURN_CHUNKED_MAX_BYTES_CAP;
    first.return_chunked = true;
    assert_eq!(run(&f, &runner, &first, &bytes).await, "printed");
    let replay =
        |runner: &Runner| serde_json::to_value(runner.replay(first.job_id, 0).unwrap()).unwrap();
    let expected = replay(&runner);
    assert!(runner
        .replay(first.job_id, 0)
        .unwrap()
        .iter()
        .any(|frame| matches!(frame, Frame::ReturnChunk(_))));
    let record = fs::read(runner.record_path(first.job_id)).unwrap();
    drop(runner);

    let runner = open(&config);
    let fixed = {
        let inner = runner.core.inner.lock().unwrap();
        assert_eq!(
            inner.jobs[&first.job_id].fixed_path_account.as_deref(),
            Some(ACCOUNT)
        );
        inner.catalog.workspaces[&first.workspace_key]
            .fixed_path
            .clone()
            .unwrap()
    };
    assert!(fixed.starts_with("/w/acct-01ARZ3NDEKTSV4RRFFQ69G5FAV/"));
    assert_eq!(
        runner.job_config(first.job_id).account_subject.as_deref(),
        Some(ACCOUNT)
    );

    // The leftover result.txt is not part of the next snapshot, so the
    // ordinary reuse removes it and keeps target/.
    let (second, bytes) = job(&f, "second", "test ! -e result.txt && cat target/built");
    take_over(&runner, &second);
    assert_eq!(run(&f, &runner, &second, &bytes).await, "warm");
    assert!(!Path::new(&first.workspace_key).exists());
    assert_eq!(replay(&runner), expected);
    assert_eq!(fs::read(runner.record_path(first.job_id)).unwrap(), record);
    let inner = runner.core.inner.lock().unwrap();
    assert!(!inner.catalog.workspaces.contains_key(&first.workspace_key));
    assert_eq!(
        inner.catalog.workspaces[&second.workspace_key]
            .fixed_path
            .as_ref(),
        Some(&fixed)
    );
}

/// A runner with one checkout, `donor`, that an earlier job of `ACCOUNT` left,
/// and the request of a job in the folder `next`.
fn idle_machine(f: &Fixture) -> (Runner, PathBuf, Run) {
    let mut config = config(f);
    config.manual_tick = true;
    let runner = open(&config);
    let (request, _) = job(f, "next", "true");
    let donor = f.scratch.join("remote/worktrees/donor");
    fs::create_dir_all(donor.join("target")).unwrap();
    fs::write(donor.join("target/built"), "warm").unwrap();
    let fixed = paths::fixed_paths_for(&config, Some(ACCOUNT), &request)
        .unwrap()
        .unwrap();
    let mut inner = runner.core.inner.lock().unwrap();
    inner.catalog.workspaces.insert(
        text(&donor).into(),
        Workspace {
            repository: f.root.clone(),
            used_ms: runner.now(),
            fixed_path: Some(text(&fixed.checkout).into()),
            ..Workspace::default()
        },
    );
    runner.catalog(&inner).unwrap();
    drop(inner);
    (runner, donor, request)
}

#[test]
fn only_the_same_repositorys_checkout_moves() {
    let f = Fixture::new();
    let (runner, donor, request) = idle_machine(&f);
    let other = f.scratch.join("remote/worktrees/other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("source"), "other").unwrap();
    runner.core.inner.lock().unwrap().catalog.workspaces.insert(
        text(&other).into(),
        Workspace {
            repository: "/other/repository".into(),
            ..Workspace::default()
        },
    );
    take_over(&runner, &request);
    assert!(!donor.exists());
    assert_eq!(
        fs::read(Path::new(&request.workspace_key).join("target/built")).unwrap(),
        b"warm"
    );
    assert_eq!(fs::read(other.join("source")).unwrap(), b"other");
    let saved = paths::catalog::Split::read(&runner.core.trees.state)
        .unwrap()
        .loaded();
    assert_eq!(
        saved.workspaces.keys().cloned().collect::<Vec<_>>(),
        [request.workspace_key.clone(), text(&other).to_owned()]
    );
    // The folder has a checkout now, so its next job has nothing to take over.
    let inner = runner.core.inner.lock().unwrap();
    assert_eq!(
        runner.take_over(&inner, &request, Some(&lease(request.job_id, ACCOUNT))),
        TakeOver::Nothing
    );
}

type Change = fn(&Fixture, &Runner, &mut Inner, &mut Run, &str);

#[test]
fn every_unmet_condition_leaves_the_checkout_where_it_is() {
    fn donor<'a>(inner: &'a mut Inner, key: &str) -> &'a mut Workspace {
        inner.catalog.workspaces.get_mut(key).unwrap()
    }
    fn siblings(f: &Fixture) -> Vec<SiblingSnapshot> {
        f.run("true").0.siblings
    }
    let refused: [(&str, Change); 15] = [
        ("was not used at", |_, _, inner, _, key| {
            donor(inner, key).fixed_path = None
        }),
        ("was not used at", |_, _, inner, _, key| {
            let fixed = donor(inner, key).fixed_path.as_mut().unwrap();
            *fixed = fixed.replace("G5FAV", "G5FAW");
        }),
        ("request has siblings", |f, _, _, request, _| {
            request.siblings = siblings(f)
        }),
        ("donor has siblings", |f, _, inner, _, key| {
            donor(inner, key).siblings = siblings(f)
        }),
        ("exactly one checkout", |f, _, inner, _, key| {
            let copy = donor(inner, key).clone();
            let third = f.scratch.join("remote/worktrees/third");
            inner.catalog.workspaces.insert(text(&third).into(), copy);
        }),
        ("not finished", |f, runner, inner, _, _| {
            let (request, _) = job(f, "unrelated", "true");
            let live = Job::new(request.job_id, Some(request), runner.now(), 1, 1);
            inner.jobs.insert(live.id, live);
        }),
        ("not finished", |f, _, inner, _, _| {
            let (request, _) = job(f, "unrelated", "true");
            inner
                .preparing
                .insert(Uuid::now_v7(), prepare_for(&request));
        }),
        ("not finished", |f, _, inner, _, _| {
            let (request, _) = job(f, "unrelated", "true");
            inner.admitting.insert(Uuid::now_v7(), request);
        }),
        ("draining", |_, _, inner, _, _| {
            inner.drain_deadline = Some(Instant::now());
        }),
        ("being settled", |_, _, inner, _, key| {
            inner.reserved.insert(
                key.into(),
                Reservation {
                    repository: String::new(),
                    commit: String::new(),
                    siblings: Vec::new(),
                    since_ms: 0,
                },
            );
        }),
        ("being settled", |_, _, inner, _, _| {
            inner.starting.insert(Uuid::now_v7());
        }),
        ("being settled", |_, _, inner, _, _| {
            inner.finalizing.insert(Uuid::now_v7());
        }),
        ("trimmed or deleted", |_, _, inner, _, key| {
            inner.dropping.insert(key.into());
        }),
        ("being removed", |_, runner, _, _, _| {
            // Leaves the count raised, as a cleanup that has not ended does.
            std::mem::forget(crate::cleanup::BackgroundDelete::new(
                runner.core.background_deletes.clone(),
            ));
        }),
        ("non-empty destination", |_, _, _, request, _| {
            for name in ["one", "two"] {
                fs::create_dir_all(Path::new(&request.workspace_key).join(name)).unwrap();
            }
        }),
    ];
    for (reason, change) in refused {
        let f = Fixture::new();
        let (runner, donor, mut request) = idle_machine(&f);
        let log = capture_runner_logs(|| {
            let mut inner = runner.core.inner.lock().unwrap();
            change(&f, &runner, &mut inner, &mut request, text(&donor));
            runner.take_over_checkout(&mut inner, &request, Some(&lease(request.job_id, ACCOUNT)));
            assert!(inner.catalog.workspaces.contains_key(text(&donor)));
            assert!(!inner
                .catalog
                .workspaces
                .contains_key(&request.workspace_key));
            // The fixture's teardown waits for the runner to be idle.
            inner.jobs.clear();
            inner.starting.clear();
            inner.finalizing.clear();
        });
        assert!(log.contains(reason), "expected {reason:?}: {log}");
        assert_eq!(fs::read(donor.join("target/built")).unwrap(), b"warm");
        assert!(fs::read_dir(f.scratch.join("remote"))
            .unwrap()
            .all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".adopt-")
            }));
    }
}

#[test]
fn a_job_of_another_or_no_account_never_takes_a_checkout_over() {
    let f = Fixture::new();
    let (runner, donor, request) = idle_machine(&f);
    let mut inner = runner.core.inner.lock().unwrap();
    for account in [Some(OTHER_ACCOUNT), Some("acct:test"), None] {
        let lease = account.map(|account| lease(request.job_id, account));
        assert!(matches!(
            runner.take_over(&inner, &request, lease.as_ref()),
            TakeOver::Refused(_)
        ));
        runner.take_over_checkout(&mut inner, &request, lease.as_ref());
        assert!(donor.join("target/built").is_file());
    }
    assert_eq!(
        runner.take_over(&inner, &request, Some(&lease(request.job_id, ACCOUNT))),
        TakeOver::Ready
    );
}

#[test]
fn admission_waits_for_an_earlier_jobs_cleanup_but_not_for_ever() {
    let f = Fixture::new();
    let (runner, _donor, request) = idle_machine(&f);
    let lease = lease(request.job_id, ACCOUNT);
    let cleanup = crate::cleanup::BackgroundDelete::new(runner.core.background_deletes.clone());
    let limit = Duration::from_millis(100);
    let started = Instant::now();
    runner.await_checkout_cleanup(&request, Some(&lease), limit);
    assert!(started.elapsed() >= limit);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(limit);
            drop(cleanup);
        });
        runner.await_checkout_cleanup(&request, Some(&lease), Duration::from_secs(60));
    });
    let inner = runner.core.inner.lock().unwrap();
    assert_eq!(
        runner.take_over(&inner, &request, Some(&lease)),
        TakeOver::Ready
    );
}

/// Admission itself takes the step, before its sweep deletes idle checkouts.
#[test]
fn admission_moves_the_checkout_only_as_root() {
    let f = Fixture::new();
    let (runner, donor, request) = idle_machine(&f);
    let log = capture_runner_logs(|| {
        assert!(matches!(
            runner
                .accept_tenant(request.clone(), &lease(request.job_id, ACCOUNT))
                .unwrap(),
            Admission::Accepted(_)
        ));
    });
    assert!(!donor.exists());
    let taken_over = Path::new(&request.workspace_key)
        .join("target/built")
        .exists();
    assert_eq!(taken_over, unsafe { libc::geteuid() } == 0);
    assert_eq!(
        log.contains("checkout adoption requires root"),
        !taken_over,
        "{log}"
    );
}

#[test]
fn only_a_boat_jobs_lease_names_the_account_of_its_fixed_path() {
    for (boat, subject, expected) in [
        (true, ACCOUNT, Some(ACCOUNT)),
        (true, "acct:test", None),
        (true, "acct:01ARZ3NDEKTSV4RRFFQ69G5FA/", None),
        (false, ACCOUNT, None),
    ] {
        let f = Fixture::new();
        let mut config = if boat { config(&f) } else { f.config() };
        config.manual_tick = true;
        // In the Boat profile even a configured account does not count.
        config.account_subject = Some(OTHER_ACCOUNT.into());
        let runner = open(&config);
        let (request, _) = job(&f, "first", "true");
        runner
            .accept_tenant(request.clone(), &lease(request.job_id, subject))
            .unwrap();
        let record = fs::read_to_string(runner.record_path(request.job_id)).unwrap();
        assert_eq!(record.contains("fixed_path_account"), expected.is_some());
        let config = runner.job_config(request.job_id);
        if boat {
            assert_eq!(config.account_subject.as_deref(), expected);
            let fixed = paths::fixed_paths(&config, &request);
            assert_eq!(fixed.is_ok(), expected.is_some(), "{fixed:?}");
        } else {
            assert_eq!(config.account_subject.as_deref(), Some(OTHER_ACCOUNT));
        }
    }
}

#[test]
fn an_older_catalog_entry_loads_and_an_entry_without_a_fixed_path_omits_it() {
    let mut entry = serde_json::to_value(Workspace::default()).unwrap();
    assert!(entry.get("fixed_path").is_none());
    let older: Workspace = serde_json::from_value(entry.take()).unwrap();
    assert!(older.fixed_path.is_none());
}

#[test]
fn checkouts_move_within_a_mapped_root_and_never_between_roots() {
    for (from, moves) in [("/home/u/donor", true), ("", false)] {
        let f = Fixture::new();
        let mut config = config(&f);
        config.manual_tick = true;
        let home = f.scratch.join("callers/home");
        fs::create_dir_all(&home).unwrap();
        config.caller_roots =
            vec![crate::CallerRoot::parse(&format!("/home={}", home.display())).unwrap()];
        let runner = open(&config);
        let (mut request, _) = job(&f, "unused", "true");
        request.repository_root = "/home/u/repository".into();
        request.workspace_key = "/home/u/next".into();
        request.cwd = request.workspace_key.clone();
        let from = if from.is_empty() {
            f.key.as_str()
        } else {
            from
        };
        let source = paths::host_path(&config, from);
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("built"), "warm").unwrap();
        let fixed = paths::fixed_paths_for(&config, Some(ACCOUNT), &request)
            .unwrap()
            .unwrap();
        runner.core.inner.lock().unwrap().catalog.workspaces.insert(
            from.into(),
            Workspace {
                repository: request.repository_root.clone(),
                fixed_path: Some(text(&fixed.checkout).into()),
                ..Workspace::default()
            },
        );
        let log = capture_runner_logs(|| take_over(&runner, &request));
        assert_eq!(source.join("built").exists(), !moves, "{log}");
        assert_eq!(home.join("u/next/built").exists(), moves);
    }
}

#[test]
fn startup_removes_interrupted_moves_below_every_checkout_root() {
    let f = Fixture::new();
    let mut config = config(&f);
    config.manual_tick = true;
    let home = f.scratch.join("callers/home");
    fs::create_dir_all(&home).unwrap();
    config.caller_roots =
        vec![crate::CallerRoot::parse(&format!("/home={}", home.display())).unwrap()];
    drop(open(&config));
    let roots = [home, f.scratch.join("remote")];
    for root in &roots {
        save(root, ".adopt-crashed/target/built", "orphan");
        save(root, "u/checkout/source", "keep");
    }
    drop(open(&config));
    for root in &roots {
        assert!(!root.join(".adopt-crashed").exists());
        assert!(root.join("u/checkout/source").is_file());
    }
}
