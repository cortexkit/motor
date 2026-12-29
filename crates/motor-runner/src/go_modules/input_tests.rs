use super::{
    manifest::{self, Destination, Kind, Local},
    name::{canonical_version, escape_pin, public_path, EscapedPin},
    snapshot::{Reader, Selected},
    Control, InputError,
};
use crate::{
    caller_path,
    setup_control::{self, SetupControl, Step, StopReason, Stopped},
    workspace,
};
use cortexkit_test_support::ScratchDir;
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

const MOD: &str =
    "module example.org/project\ngo 1.24\nrequire github.com/Owner/dep v1.2.3 // indirect\n";

pub(super) struct Repo {
    root: ScratchDir,
    git_dir: PathBuf,
    tree: String,
}

impl Repo {
    pub(super) fn new(files: &[(&str, &str)]) -> Self {
        let root = ScratchDir::new("go-snapshot-inputs");
        git(root.path(), &["init", "--quiet"]);
        for (path, text) in files {
            let file = root.path().join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        git(root.path(), &["add", "--all"]);
        let tree = git(root.path(), &["write-tree"]);
        Self {
            git_dir: root.path().join(".git"),
            root,
            tree,
        }
    }

    pub(super) fn reader<'a>(&'a self, control: &'a Control<'a>) -> Reader<'a> {
        Reader::new(caller_path::host(&self.git_dir), &self.tree, control)
    }

    fn select(&self, cwd: &str) -> Result<Option<Selected>, InputError> {
        self.reader(&control(&|| Ok(()))).select(Path::new(cwd))
    }
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim_end().into()
}

pub(super) fn control(stop: &(dyn Fn() -> io::Result<()> + Sync)) -> Control<'_> {
    Control::new(stop, Instant::now() + Duration::from_secs(60))
}

fn modules(selected: &Selected) -> Vec<&Path> {
    selected
        .modules
        .iter()
        .map(|module| module.path.as_path())
        .collect()
}

#[test]
fn absent_module_has_no_plan_input_and_does_not_list_the_tree() {
    let repo = Repo::new(&[
        ("app/src/main.rs", "placeholder source"),
        ("fixture/go.mod", MOD),
    ]);
    workspace::sharing_tree_listings(|| {
        let before = workspace::TREES_LISTED.get();
        assert!(repo.select("app/src").unwrap().is_none());
        assert!(workspace::kept_tree_entries(&repo.tree).is_none());
        assert_eq!(workspace::TREES_LISTED.get(), before);

        workspace::tree_entries(&repo.git_dir, &repo.tree).unwrap();
        let control = control(&|| Ok(()));
        // A kept listing supplies names even when the object store cannot be
        // opened; the no-Go branch never reads a blob.
        let missing = repo.git_dir.join("missing");
        let mut reader = Reader::new(caller_path::host(&missing), &repo.tree, &control);
        assert!(reader.select(Path::new("app/src")).unwrap().is_none());
        assert_eq!(workspace::TREES_LISTED.get(), before + 1);
    });
}

#[test]
fn literal_nested_candidate_reads_only_trusted_snapshot() {
    let repo = Repo::new(&[
        ("go.mod", "module example.org/root\n"),
        ("[app]/go.mod", MOD),
        ("a/go.mod", "malformed fixture"),
        ("[app]/src/main.go", "package main"),
    ]);
    fs::write(repo.root.path().join("[app]/go.mod"), "not the snapshot").unwrap();
    let check = || Ok(());
    let control = control(&check);
    let entry = workspace::snapshot_path_entry(
        caller_path::host(&repo.git_dir),
        &repo.tree,
        "[app]/go.mod",
        control.deadline,
        &check,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        (entry.mode.as_str(), entry.kind.as_str()),
        ("100644", "blob")
    );
    assert_eq!(
        entry.oid,
        git(
            repo.root.path(),
            &["rev-parse", &format!("{}:[app]/go.mod", repo.tree)]
        )
    );
    let selected = repo.select("[app]/src").unwrap().unwrap();
    assert_eq!(modules(&selected), [Path::new("[app]/go.mod")]);
    assert_eq!(
        selected.modules[0].manifest.requires[0].path,
        "github.com/Owner/dep"
    );
}

#[test]
fn nearest_workspace_lists_only_explicit_normalized_members() {
    let repo = Repo::new(&[
        ("go.work", "use .\n"),
        ("go.mod", MOD),
        ("lib/go.mod", MOD),
        (
            "nested/go.work",
            "use (\n .\n ../lib\n ../../sibling\n ../../..\n /absolute\n C:/absolute\n)\n",
        ),
        ("nested/go.mod", MOD),
        ("nested/deeper/go.mod", "not an explicit workspace member"),
        ("nested/deeper/file", ""),
        ("nested/go.sum", "member sums"),
        ("nested/go.work.sum", "work sums"),
        ("go.sum", "unnamed parent sums"),
    ]);
    let selected = repo.select("nested/deeper").unwrap().unwrap();
    let workspace = selected.workspace.as_ref().unwrap();
    assert_eq!(workspace.path, Path::new("nested/go.work"));
    assert_eq!(
        workspace.manifest.uses,
        [
            Local::InSnapshot("nested".into()),
            Local::InSnapshot("lib".into()),
            Local::Unavailable("../../sibling".into()),
            Local::Unavailable("../../..".into()),
            Local::Unavailable("/absolute".into()),
            Local::Unavailable("C:/absolute".into()),
        ]
    );
    assert_eq!(
        modules(&selected),
        [Path::new("nested/go.mod"), Path::new("lib/go.mod")]
    );
    assert!(selected.unavailable_local);
    assert_eq!(
        selected
            .sums
            .iter()
            .map(|file| (file.path.as_path(), file.bytes.as_slice()))
            .collect::<Vec<_>>(),
        [
            (Path::new("nested/go.sum"), b"member sums".as_slice()),
            (Path::new("nested/go.work.sum"), b"work sums".as_slice()),
        ]
    );

    let repo = Repo::new(&[("go.mod", MOD), ("nested/go.work", "use ..\n")]);
    let selected = repo.select("nested").unwrap().unwrap();
    assert_eq!(
        selected.workspace.as_ref().unwrap().manifest.uses,
        [Local::InSnapshot(PathBuf::new())]
    );
    assert_eq!(modules(&selected), [Path::new("go.mod")]);
    assert!(!selected.unavailable_local);
}

#[test]
fn only_vendor_beside_selected_workspace_or_module_counts() {
    let files = [
        ("go.work", "use ./member\n"),
        ("member/go.mod", MOD),
        ("member/vendor/modules.txt", ""),
    ];
    let repo = Repo::new(&files);
    assert_eq!(
        modules(&repo.select("member").unwrap().unwrap()),
        [Path::new("member/go.mod")]
    );
    let repo = Repo::new(&[files[0], files[1], files[2], ("vendor/modules.txt", "")]);
    assert!(repo.select("member").unwrap().is_none());
    let repo = Repo::new(&files[1..]);
    assert!(repo.select("member").unwrap().is_none());
}

#[test]
fn replacement_paths_are_lazy_and_nonmember_policy_is_ignored() {
    let repo = Repo::new(&[
        ("app/go.mod", &format!("{MOD}replace github.com/Owner/dep => ../lib\nreplace github.com/zzz/unused => ./unread\nreplace github.com/zzz/sibling => ../../sibling\n")),
        ("lib/go.mod", "module lib\nrequire github.com/yyy/edge v1.2.3\nreplace github.com/yyy/edge => github.com/zzz/rewrite v1.0.0\nexclude github.com/yyy/edge v1.2.3\n"),
        ("lib/go.sum", "not active"), ("app/go.sum", "active"), ("app/unread/go.mod", "invalid"),
    ]);
    let control = control(&|| Ok(()));
    let mut reader = repo.reader(&control);
    let selected = reader.select(Path::new("app")).unwrap().unwrap();
    assert!(!selected.unavailable_local);
    assert_eq!(selected.sums.len(), 1);
    assert_eq!(selected.sums[0].bytes, b"active");
    let replacement = selected.modules[0]
        .manifest
        .replaces
        .values()
        .next()
        .unwrap();
    let Destination::Local(local) = replacement else {
        panic!("expected local replacement")
    };
    assert_eq!(*local, Local::InSnapshot("lib".into()));
    let module = reader.local_replacement(local).unwrap().unwrap();
    assert_eq!(module.path, Path::new("lib/go.mod"));
    assert_eq!(module.manifest.requires[0].path, "github.com/yyy/edge");
    assert!(module.manifest.replaces.is_empty());
    assert!(module.manifest.excludes.is_empty());
    assert!(Arc::ptr_eq(
        &module,
        &reader.local_replacement(local).unwrap().unwrap()
    ));
}

#[test]
fn regular_blob_only_with_size_and_replace_refs_disabled() {
    let mut repo = Repo::new(&[("go.mod", MOD), ("other", "this must not replace go.mod")]);
    let root = repo.root.path();
    let blob = git(root, &["rev-parse", ":go.mod"]);
    let other = git(root, &["rev-parse", ":other"]);
    git(root, &["replace", &blob, &other]);
    git(root, &["update-index", "--chmod=+x", "go.mod"]);
    repo.tree = git(root, &["write-tree"]);
    let control = control(&|| Ok(()));
    let objects = caller_path::host(&repo.git_dir);
    let read =
        |size| workspace::snapshot_blob_bounded(objects, &blob, size, control.deadline, &|| Ok(()));
    assert_eq!(
        read(MOD.len() - 1).unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
    assert_eq!(read(MOD.len()).unwrap(), MOD.as_bytes());
    assert!(repo.select("").unwrap().is_some());

    git(
        root,
        &[
            "update-index",
            "--cacheinfo",
            &format!("120000,{other},go.mod"),
        ],
    );
    repo.tree = git(root, &["write-tree"]);
    assert!(matches!(repo.select(""), Err(InputError::Syntax)));
    let root = repo.root.path();
    git(
        root,
        &[
            "update-index",
            "--cacheinfo",
            "160000,5555555555555555555555555555555555555555,go.mod",
        ],
    );
    repo.tree = git(root, &["write-tree"]);
    assert!(matches!(repo.select(""), Err(InputError::Syntax)));
}

#[test]
fn initial_file_and_combined_byte_limits_refuse_selection() {
    let large = " ".repeat(4 * 1024 * 1024 + 1);
    let repo = Repo::new(&[("go.mod", MOD), ("go.sum", &large)]);
    assert!(matches!(repo.select(""), Err(InputError::Limit)));

    let max = &large[..large.len() - 1];
    let repo = Repo::new(&[
        ("go.work", "use (\n ./a\n ./b\n ./c\n)\n"),
        ("a/go.mod", MOD),
        ("b/go.mod", MOD),
        ("c/go.mod", MOD),
        ("a/go.sum", max),
        ("b/go.sum", max),
        ("c/go.sum", max),
        ("go.work.sum", max),
    ]);
    assert!(matches!(repo.select(""), Err(InputError::Limit)));
}

#[test]
fn workspace_members_and_lazy_replacements_share_the_module_limit() {
    let mut work = "use (\n".to_owned();
    let mut paths = Vec::new();
    for member in 0..32 {
        work.push_str(&format!(" ./member-{member}\n"));
        paths.push(format!("member-{member}/go.mod"));
    }
    work.push_str(")\n");
    let mut files = paths
        .iter()
        .map(|path| (path.as_str(), MOD))
        .collect::<Vec<_>>();
    files.extend([("go.work", work.as_str()), ("replacement/go.mod", MOD)]);
    let repo = Repo::new(&files);
    let control = control(&|| Ok(()));
    workspace::sharing_tree_listings(|| {
        workspace::tree_entries(&repo.git_dir, &repo.tree).unwrap();
        let mut reader = repo.reader(&control);
        assert_eq!(
            reader.select(Path::new("")).unwrap().unwrap().modules.len(),
            32
        );
        assert!(matches!(
            reader.local_replacement(&Local::InSnapshot("replacement".into())),
            Err(InputError::Limit)
        ));
    });
    let overflow = format!("{work}use ./replacement\n");
    files[32].1 = &overflow;
    let repo = Repo::new(&files);
    workspace::sharing_tree_listings(|| {
        workspace::tree_entries(&repo.git_dir, &repo.tree).unwrap();
        assert!(matches!(repo.select(""), Err(InputError::Limit)));
    });
}

#[test]
fn cancellation_during_planning_is_not_an_advisory() {
    let repo = Repo::new(&[("go.mod", MOD)]);
    let checks = AtomicUsize::new(0);
    let stop = || {
        if checks.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::Interrupted, "test cancelled"))
        }
    };
    let err = repo
        .reader(&control(&stop))
        .select(Path::new(""))
        .unwrap_err();
    assert!(
        matches!(err, InputError::Stopped(error) if error.kind() == io::ErrorKind::Interrupted)
    );
    assert_eq!(checks.load(Ordering::SeqCst), 2);
}

#[test]
fn dispatch_deadline_survives_the_handoff_to_download_threads() {
    let start = Instant::now();
    let dispatch = start + Duration::from_secs(60);
    let platform = start + Duration::from_secs(20);
    let setup = Arc::new(SetupControl::with_deadline(dispatch));
    let go = setup_control::scope(setup.clone(), || {
        let _step = setup_control::enter("prepare Go dependencies");
        assert_eq!(setup.step(), Step::InstallingPackages);
        let shorter = Control::new(&|| Ok(()), platform);
        assert_eq!(shorter.deadline, platform);
        Control::new(&|| Ok(()), start + Duration::from_secs(900))
    });
    std::thread::scope(|scope| {
        scope.spawn(|| {
            assert_eq!(go.deadline, dispatch);
            assert_eq!(go.enclosing_deadline, dispatch);
        });
    });
    assert_eq!(Control::new(&|| Ok(()), platform).deadline, platform);
}

#[test]
fn expired_dispatch_deadline_records_a_typed_stop_on_a_go_worker() {
    let start = Instant::now();
    let setup = Arc::new(SetupControl::with_deadline(start - Duration::from_secs(1)));
    let expected = Stopped {
        reason: StopReason::Limit,
        step: Step::InstallingPackages,
    };
    setup_control::scope(setup.clone(), || {
        let _step = setup_control::enter("prepare Go dependencies");
        let stop = setup_control::stop_check();
        let go = Control::new(&stop, start + Duration::from_secs(600));
        assert!(setup_control::check().is_ok());
        assert_eq!(setup.stopped(), None);
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    assert!(setup_control::check().is_ok());
                    let InputError::Stopped(error) = go.check().unwrap_err() else {
                        panic!("expected a dispatch stop");
                    };
                    assert_eq!(setup.stopped(), Some(expected));
                    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
                    assert_eq!(
                        error.get_ref().unwrap().downcast_ref::<Stopped>(),
                        Some(&expected)
                    );
                })
                .join()
                .unwrap();
        });
    });
    assert_eq!(setup.step(), Step::CopyingFiles);
    assert_eq!(setup.stopped(), Some(expected));
}

#[test]
fn go_dispatch_expiry_keeps_the_first_stop_and_step() {
    let start = Instant::now();
    let setup = Arc::new(SetupControl::with_deadline(start - Duration::from_secs(1)));
    setup.stop(StopReason::JobEnded);
    setup_control::scope(setup.clone(), || {
        let _step = setup_control::enter("prepare Go dependencies");
        let stop = setup_control::stop_check();
        let go = Control::new(&stop, start + Duration::from_secs(600));
        let expected = Stopped {
            reason: StopReason::JobEnded,
            step: Step::CopyingFiles,
        };
        let error = go.check_snapshot_read().unwrap_err();
        assert_eq!(
            error.get_ref().unwrap().downcast_ref::<Stopped>(),
            Some(&expected)
        );
        assert_eq!(setup.stopped(), Some(expected));
    });
}

#[test]
fn go_platform_and_step_deadlines_do_not_stop_the_dispatch() {
    let start = Instant::now();
    let platform = start + Duration::from_secs(600);
    let setup = Arc::new(SetupControl::with_deadline(platform));
    setup_control::scope(setup.clone(), || {
        let stop = setup_control::stop_check();
        let expired_platform = Control::new(&stop, start - Duration::from_secs(1));
        let InputError::Stopped(error) = expired_platform.check().unwrap_err() else {
            panic!("expected the platform timeout");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(setup.stopped(), None);

        let mut go = Control::new(&stop, platform);
        assert!(go.deadline < platform);
        let deadline = go.deadline;
        let now = || deadline;
        go.now = &now;
        assert!(matches!(go.check(), Err(InputError::StepLimit)));
        assert_eq!(setup.stopped(), None);
    });
}

#[test]
fn setup_stop_is_visible_on_a_thread_without_setup_scope() {
    let setup = Arc::new(SetupControl::new());
    let stop = setup_control::scope(setup.clone(), setup_control::stop_check);
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                assert!(stop().is_ok());
                setup.stop(StopReason::JobEnded);
                assert!(setup_control::check().is_ok());
                assert!(setup_control::is_stopped(&stop().unwrap_err()));
            })
            .join()
            .unwrap();
    });
}

#[test]
fn manifest_directive_matrix_with_comments_and_quotes() {
    let control = control(&|| Ok(()));
    let dir = Path::new("app");
    for (directive, single, block) in [
        (
            "module",
            r#""example.org/\x70roject""#,
            Some(r#""example.org/project""#),
        ),
        ("go", "1.27rc1", None),
        ("toolchain", "go1.27.5", None),
        ("godebug", "default=go1.27", Some("default=go1.27")),
        (
            "require",
            r#""github.com/Owner/dep" "v1.2.3""#,
            Some("github.com/Owner/dep v1.2.3"),
        ),
        (
            "exclude",
            "github.com/Owner/dep v1.0.0",
            Some("github.com/Owner/dep v1.0.0"),
        ),
        (
            "replace",
            r#"github.com/Owner/dep => "../local space""#,
            Some("github.com/Owner/dep v1.2.3 => github.com/new/dep v2.0.0+incompatible"),
        ),
        ("retract", "v1.2.3", Some("[v1.0.0, v2.0.0]")),
        (
            "tool",
            "golang.org/x/tools/cmd/stringer",
            Some("golang.org/x/tools/cmd/stringer"),
        ),
        ("ignore", r#""fixtures//golden files""#, Some("./fixtures")),
    ] {
        let base = if directive == "module" {
            ""
        } else {
            "module example.org/project\n"
        };
        let single = format!("{base}// header\n{directive} {single} // suffix\n");
        let parsed = manifest::parse(single.as_bytes(), Kind::Main(dir), &control)
            .unwrap_or_else(|e| panic!("{directive}: {e:?}"));
        assert_eq!(parsed.module.as_deref(), Some("example.org/project"));
        if let Some(block) = block {
            let block =
                format!("{base}{directive} ( // header\n // blank\n {block} // suffix\n)\n");
            manifest::parse(block.as_bytes(), Kind::Main(dir), &control)
                .unwrap_or_else(|e| panic!("{directive} block: {e:?}"));
        }
    }
    for (directive, value, block) in [
        ("go", "1.27.5", false),
        ("toolchain", "default", false),
        ("godebug", "default=go1.27", true),
        ("use", r#""./with space""#, true),
        ("replace", "github.com/Owner/dep => ../lib", true),
    ] {
        let single = format!("{directive} {value} // suffix\n");
        manifest::parse(single.as_bytes(), Kind::Workspace(dir), &control).unwrap();
        if block {
            let block = format!("{directive} (\n {value} // suffix\n)\n");
            manifest::parse(block.as_bytes(), Kind::Workspace(dir), &control).unwrap();
        }
    }
    // Go allows an empty block, which gomod-parser 0.6.1's nonempty
    // repetition in its block parser rejects.
    let empty = b"module example.org/project\nrequire (\n)\n";
    assert!(manifest::parse(empty, Kind::Main(dir), &control)
        .unwrap()
        .requires
        .is_empty());
}

#[test]
fn stdlib_selection_ignores_stale_sums_and_preserves_go_pruning_boundary() {
    let repo = Repo::new(&[
        ("go.mod", "module m\ngo 1.17\n"),
        ("go.sum", "historical sum"),
    ]);
    let selected = repo.select("").unwrap().unwrap();
    assert!(selected.modules[0].manifest.requires.is_empty());
    assert!(selected.sums.is_empty());
    assert!(!selected.unavailable_local);
    let control = control(&|| Ok(()));
    for (go, pruning) in [
        ("", false),
        ("go 1.16.8", false),
        ("go 1.17rc1", false),
        ("go 1.17", true),
        ("go 1.100.0", true),
    ] {
        let text = format!("module m\n{go}\n");
        let parsed = manifest::parse(text.as_bytes(), Kind::Main(Path::new("")), &control).unwrap();
        assert_eq!(
            parsed.go.is_some_and(manifest::GoVersion::supports_pruning),
            pruning,
            "{go}"
        );
    }
}

#[test]
fn unsupported_and_conflicting_initial_directives_produce_no_selection() {
    for invalid in [
        "unknown arg\n",
        "require a.example.com/x v1.2\n",
        "tool a.example.com/x /* no */\n",
        "replace github.com/aa/dep => ./x\nreplace github.com/aa/dep => ./y\n",
        "replace github.com/aa/dep => ../x\nreplace github.com/aa/dep => ../y\n",
        "replace github.com/aa/dep => ./x v1.0.0\n",
        "require (\n github.com/aa/dep v1.0.0\n",
        "go (\n 1.24\n)\n",
    ] {
        let repo = Repo::new(&[("go.mod", &format!("module m\n{invalid}"))]);
        assert!(
            matches!(repo.select(""), Err(InputError::Syntax)),
            "{invalid}"
        );
    }
}

#[test]
fn remote_names_and_versions_are_validated_then_escaped_separately() {
    for suffix in [
        "local",
        "localhost",
        "internal",
        "intranet",
        "lan",
        "corp",
        "home",
        "home.arpa",
        "private",
        "test",
        "invalid",
        "example",
    ] {
        assert!(!public_path(&format!(
            "git.team.{}/lib",
            suffix.to_ascii_uppercase()
        )));
        assert!(!public_path(&format!("{suffix}/lib")));
    }
    for rejected in [
        "127.0.0.1/lib",
        "[::1]/lib",
        "0x7f.0.0.1/lib",
        "github/lib",
        "host..org/lib",
        "https://github.com/x",
        "/github.com/x",
        "C:/github.com/x",
        "github.com//lib",
        "github.com/../lib",
        "github.com/./lib",
        "github.com/x\\y",
        "github.com/x%2fy",
        "github.com/x?y",
        "github.com/x@y",
        "github.com/x\0y",
        "github.com/AUX.go",
        "github.com/lpt9",
        "github.com/x:y",
        "github.com/x.",
        "github.com/x ",
        "github.com/x/@v",
        "github.com/!owner",
        "github.com/some~1",
    ] {
        assert!(escape_pin(rejected, "v1.2.3").is_none(), "{rejected}");
    }
    assert!(public_path("internal-tools.org/example/lib"));
    assert!(public_path("github.com/Team/Internal"));
    assert_eq!(
        escape_pin("github.com/Owner/Lib", "v0.0.0-20240102123456-abcdef123456"),
        Some(EscapedPin {
            path: "github.com/!owner/!lib".into(),
            version: "v0.0.0-20240102123456-abcdef123456".into(),
        })
    );
    assert_eq!(
        escape_pin("golang.org/x/net", "v1.2.3-RC.1+incompatible")
            .unwrap()
            .version,
        "v1.2.3-!r!c.1+incompatible"
    );
    for rejected in [
        "v1",
        "1.2.3",
        "v01.2.3",
        "v1.2.3-",
        "v1.2.3-.x",
        "v1.2.3-01",
        "v1.2.3+build",
        "v1.2.3/extra",
        "v1.2.3%2f",
        "v1.2.3.",
    ] {
        assert!(!canonical_version(rejected), "{rejected}");
    }
}
