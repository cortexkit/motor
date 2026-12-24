use super::*;
use motor_protocol::{
    BytePayload, HostedUsage, IgnoredWrites, Outcome, Output, OutputStream, PathMapping,
    QueueStatus, Refusal, RefusalReason, RepositoryCandidates, ReturnManifest, ReturnManifestEntry,
    ReturnResult, ReturnedFile, Run, SetupProgress, UntrackedFiles, Uuid,
};

const ANA: &str = r"C:\Users\Ana\shop";
const STAND_IN: &str = "/Users/win-c/Users/Ana/shop";

#[test]
fn a_windows_folder_and_its_stand_in_lead_to_each_other() {
    for (path, expected) in [
        (ANA, STAND_IN),
        (r"D:\work\shop", "/Users/win-d/work/shop"),
        (
            r"C:\Bücher für Ana\日本",
            "/Users/win-c/Bücher für Ana/日本",
        ),
        (r"E:\", "/Users/win-e"),
        // The disk's letter case stays, except for the drive letter.
        (r"C:\users\ANA", "/Users/win-c/users/ANA"),
    ] {
        assert_eq!(stand_in(path).as_deref(), Ok(expected), "{path}");
        assert_eq!(real_path(expected).as_deref(), Some(path), "{expected}");
        let verbatim = format!(r"\\?\{path}");
        assert_eq!(stand_in(&verbatim).as_deref(), Ok(expected), "{verbatim}");
        assert_eq!(plain(&verbatim), path);
        assert_eq!(plain(path), path);
    }
    for (path, expected) in [
        ("c:/Users/Ana/shop", ANA),
        (r"C:\Users\\Ana\.\shop\", ANA),
        (r"\\?\UNC\nas\builds\shop", r"\\nas\builds\shop"),
        ("//nas/builds/shop", r"\\nas\builds\shop"),
        ("shop", "shop"),
    ] {
        assert_eq!(plain(path), expected, "{path}");
    }
    assert_eq!(stand_in("c:/Users/Ana/shop").as_deref(), Ok(STAND_IN));
}

#[test]
fn only_a_stand_in_has_a_real_path() {
    for path in [
        "/Users/ana/shop",
        "/Users/win-cc/shop",
        "/Users/win-C/shop",
        "/Users/win-",
        "/Users/win-1/shop",
        "/home/win-c/shop",
        "Users/win-c/shop",
        "",
    ] {
        assert_eq!(real_path(path), None, "{path}");
    }
}

#[test]
fn a_folder_runners_cannot_hold_is_refused_with_a_sentence() {
    for path in [
        r"\\nas\builds\shop",
        r"\\?\UNC\nas\builds\shop",
        r"\\?\unc\nas\builds\shop",
        "//nas/builds/shop",
    ] {
        assert_eq!(stand_in(path), Err(Unsupported::Network), "{path}");
    }
    for path in [
        r"\\?\Volume{26a21bda-a627-11d7-9931-806e6f6e6963}\shop",
        r"\\?\GLOBALROOT\Device\HarddiskVolume3\shop",
        r"\\.\CdRom0\shop",
    ] {
        assert_eq!(stand_in(path), Err(Unsupported::NoLetter), "{path}");
    }
    for path in [
        "", "shop", r"\shop", "/shop", "C:", "C:shop", "1:\\shop", "ü:\\",
    ] {
        assert_eq!(stand_in(path), Err(Unsupported::NotAbsolute), "{path}");
    }
    assert_eq!(stand_in(r"C:\a\..\b"), Err(Unsupported::Parent));
    let long = "ü".repeat(128);
    for name in [
        "a.",
        "a ",
        "a:b",
        "a?",
        "a\u{7}",
        "aux",
        "NUL.txt",
        "com1",
        "Lpt³.log",
        "CON .x",
        "conin$",
        &long,
    ] {
        let refused = stand_in(&format!(r"C:\work\{name}\shop")).unwrap_err();
        assert!(
            matches!(&refused, Unsupported::Name(found, _) if found == name),
            "{name}: {refused:?}"
        );
    }
    for name in ["com", "com0", "com10", "auxiliary", ".git", "a.b c", "c'd"] {
        assert!(stand_in(&format!(r"C:\{name}")).is_ok(), "{name}");
    }
    // The person knows nothing of the stand-in, so no sentence names it.
    for refused in [
        Unsupported::Network,
        Unsupported::NoLetter,
        Unsupported::NotAbsolute,
        Unsupported::Parent,
        stand_in(r"C:\aux").unwrap_err(),
    ] {
        let text = refused.to_string();
        assert!(!text.contains("/Users") && !text.contains("win-"), "{text}");
    }
}

#[test]
fn a_new_request_gets_the_spelling_of_the_disk() {
    let mut request = RunRequest::new(
        "c:/users/ana/SHOP",
        r"C:\Users\Ana\main",
        r"C:\users\ana\shop\app",
        "true",
    )
    .with_siblings(vec![r"S:\lib".into(), r"C:\gone".into()]);
    let mut returns = [
        r"C:\USERS\ana\shop\dist\App.exe".to_owned(),
        "c:/users/ana/SHOP/a/../b".to_owned(),
        r"C:\Users\Ana\shopping\x".to_owned(),
    ];
    let disk = |path: &str| {
        let path = plain(path).to_lowercase();
        Some(
            match path.as_str() {
                r"c:\users\ana\shop" => r"\\?\C:\Users\Ana\shop",
                r"c:\users\ana\main" => r"\\?\C:\Users\Ana\main",
                r"c:\users\ana\shop\app" => r"\\?\C:\Users\Ana\shop\App",
                // A letter given to a folder with `subst`.
                r"s:\lib" => r"\\?\D:\code\lib",
                _ => return None,
            }
            .to_owned(),
        )
    };
    settle_with(&mut request, &mut returns, disk);
    assert_eq!(request.workspace_key, ANA);
    assert_eq!(request.repository_root, r"C:\Users\Ana\main");
    assert_eq!(request.cwd, r"C:\Users\Ana\shop\App");
    assert_eq!(request.siblings, [r"D:\code\lib", r"C:\gone"]);
    assert_eq!(
        returns,
        [
            r"C:\Users\Ana\shop\dist\App.exe",
            r"C:\Users\Ana\shop\a\..\b",
            r"C:\Users\Ana\shopping\x",
        ]
    );
    let settled = (request.clone(), returns.clone());
    settle_with(&mut request, &mut returns, disk);
    assert_eq!((request, returns), settled);

    // The main caller sends the first two as `canonicalize` returns them on
    // Windows and the working folder without the prefix.
    let mut request = RunRequest::new(
        r"\\?\C:\Users\Ana\shop",
        r"\\?\C:\Users\Ana\main",
        r"C:\Users\Ana\shop\App",
        "true",
    )
    .with_siblings(vec![r"\\?\D:\code\lib".into()]);
    // The same texts result if the disk cannot be asked.
    for disk in [&disk as &dyn Fn(&str) -> Option<String>, &|_: &str| None] {
        settle_with(&mut request, &mut [], disk);
        assert_eq!(request.workspace_key, ANA);
        assert_eq!(request.repository_root, r"C:\Users\Ana\main");
        assert_eq!(request.cwd, r"C:\Users\Ana\shop\App");
        assert_eq!(request.siblings, [r"D:\code\lib"]);
    }

    // A workspace opened through a drive letter that stands for a folder.
    let mut request = RunRequest::new(r"S:\lib", r"S:\lib", r"S:\lib", "true");
    let mut returns = [r"s:\LIB\out.txt".to_owned()];
    settle_with(&mut request, &mut returns, disk);
    assert_eq!(returns, [r"D:\code\lib\out.txt"]);
}

#[test]
fn requested_files_are_checked_with_their_stand_ins() {
    let check = |workspace: &str, path: &str| {
        Caller::Windows.validate_returns(workspace, &[path.to_owned()], 1, false)
    };
    assert_eq!(check(ANA, r"C:\Users\Ana\shop\dist\a"), Ok(()));
    for path in [
        r"C:\Users\Ana\shopping\a",
        r"C:\Users\Ana\shop\..\a",
        r"D:\Users\Ana\shop\a",
        "dist/a",
    ] {
        assert_eq!(check(ANA, path), Err("return_paths_exceeded"), "{path}");
    }
    assert_eq!(
        Caller::Windows.returned(ANA, &["c:/users/ana/shop/dist/a".into()]),
        [r"C:\Users\Ana\shop\dist\a"]
    );
    assert_eq!(
        Caller::Same.validate_returns("/w", &["/w/a".into()], 1, false),
        Ok(())
    );
}

fn translated(text: &str) -> String {
    let mut text = text.to_owned();
    Towards::Caller.text(&mut text);
    text
}

#[test]
fn text_from_a_job_names_the_real_folder() {
    for (text, expected) in [
        // A Linux or macOS job keeps forward slashes.
        (
            "  --> /Users/win-c/Users/Ana/shop/src/a.rs:3:5\n",
            "  --> C:/Users/Ana/shop/src/a.rs:3:5\n",
        ),
        ("-I/Users/win-d/inc /Users/win-c/x", "-ID:/inc C:/x"),
        (
            "file:///Users/win-c/Users/Ana/a.html",
            "file:///C:/Users/Ana/a.html",
        ),
        ("(/Users/win-d)", "(D:/)"),
        ("/Users/win-d", "D:/"),
        // A Windows job, with either separator.
        (
            r"C:\m\Users\win-c\Users\Ana\shop\src\a.cs(3,5)",
            r"C:\Users\Ana\shop\src\a.cs(3,5)",
        ),
        ("C:/m/Users/win-d/work/a.c", "D:/work/a.c"),
        (r"c:\m\Users\win-c\x", r"C:\x"),
        (r"\\?\C:\m\Users\win-c\x", r"\\?\C:\x"),
        ("file:///C:/m/Users/win-c/x", "file:///C:/x"),
        (r#"{"p":"C:\\m\\Users\\win-c\\x"}"#, r#"{"p":"C:\\x"}"#),
        ("/c/m/Users/win-d/work", "/d/work"),
        (r"C:\m\Users\win-d", r"D:\"),
        // Not a stand-in.
        (
            "/Users/win-cc/x /Users/win-C/x",
            "/Users/win-cc/x /Users/win-C/x",
        ),
        ("/Users/win-c.old", "/Users/win-c.old"),
        (r"C:\m\Users\ana win-c", r"C:\m\Users\ana win-c"),
        ("/home/win-c/x", "/home/win-c/x"),
    ] {
        assert_eq!(translated(text), expected, "{text}");
    }
}

/// Records keep their numbers, so each is translated alone. Wherever a path is
/// cut, the two records together show one form of it or the other, never a mix.
#[test]
fn a_path_cut_between_two_records_stays_readable() {
    for (source, expected) in [
        ("/Users/win-c/Users/Ana", "C:/Users/Ana"),
        (r"C:\m\Users\win-d\work", r"D:\work"),
        (r"C:\\m\\Users\\win-d\\work", r"D:\\work"),
        ("/c/m/Users/win-d/work", "/d/work"),
    ] {
        for cut in 0..=source.len() {
            let part = |text: &str| {
                real_text(text.as_bytes(), false).unwrap_or_else(|| text.as_bytes().to_vec())
            };
            let shown = [part(&source[..cut]), part(&source[cut..])].concat();
            let shown = String::from_utf8(shown).unwrap();
            // `/c/m` is the only beginning before a path that is itself a
            // stand-in, so a cut inside it leaves its rest in front.
            let inside_prefix = source.starts_with("/c/m") && (1..=4).contains(&cut);
            assert!(
                shown == expected || shown == source || inside_prefix,
                "{source} cut at {cut}: {shown}"
            );
        }
    }
    let binary = b"\0\xff/Users/win-c/a\xfe\0";
    assert_eq!(real_text(binary, false).unwrap(), b"\0\xffC:/a\xfe\0");
}

fn run() -> Run {
    let bundle = |repository: &str| BundleManifest {
        index: 0,
        repository: repository.into(),
        length: 0,
        sha256: String::new(),
    };
    Run {
        job_id: Uuid::nil(),
        gate_job: false,
        network: None,
        platform: None,
        workspace_key: ANA.into(),
        workspace_kind: None,
        repository_root: r"C:\Users\Ana\main".into(),
        cwd: r"C:\Users\Ana\shop\app".into(),
        command: r"type C:\Users\Ana\shop\a.txt".into(),
        env: [("CONFIG".into(), r"C:\Users\Ana\shop\c".into())].into(),
        weight_hint: None,
        timeout: None,
        return_paths: vec![r"C:\Users\Ana\shop\dist\a".into()],
        return_max_bytes: 1,
        return_chunked: false,
        queue_wait_limit_s: 1,
        snapshot_commit: String::new(),
        tree_hash: String::new(),
        integration_tip: String::new(),
        siblings: vec![SiblingSnapshot {
            canonical_path: r"D:\lib".into(),
            commit: String::new(),
            tree_hash: String::new(),
            base_commit: None,
        }],
        bundles: vec![bundle(r"D:\lib"), bundle("https://example.com/a.git")],
        git_dependencies: Vec::new(),
        base_commit: None,
    }
}

#[test]
fn a_runner_gets_stand_ins_and_the_unchanged_command() {
    let mut frame = Frame::Run(run());
    Caller::Windows.outgoing(&mut frame).unwrap();
    let Frame::Run(sent) = &frame else { panic!() };
    assert_eq!(sent.workspace_key, STAND_IN);
    assert_eq!(sent.repository_root, "/Users/win-c/Users/Ana/main");
    assert_eq!(sent.cwd, "/Users/win-c/Users/Ana/shop/app");
    assert_eq!(sent.return_paths, ["/Users/win-c/Users/Ana/shop/dist/a"]);
    assert_eq!(sent.siblings[0].canonical_path, "/Users/win-d/lib");
    assert_eq!(sent.bundles[0].repository, "/Users/win-d/lib");
    assert_eq!(sent.bundles[1].repository, "https://example.com/a.git");
    assert_eq!((&sent.command, &sent.env), (&run().command, &run().env));

    let mut have = Frame::Have {
        repositories: vec![RepositoryCandidates {
            repository: ANA.into(),
            commits: vec!["c".into()],
        }],
        git_dependencies: vec!["https://example.com/a.git".into()],
    };
    Caller::Windows.outgoing(&mut have).unwrap();
    let Frame::Have { repositories, .. } = have else {
        panic!()
    };
    assert_eq!(repositories[0].repository, STAND_IN);
    // The runner's answer names the repository as the snapshot does.
    let mut reply = Frame::HaveReply {
        repositories,
        git_dependencies: None,
    };
    Caller::Windows.incoming(&mut reply).unwrap();
    assert!(matches!(&reply, Frame::HaveReply { repositories, .. }
        if repositories[0].repository == ANA));

    let mut run = run();
    run.cwd = r"\\nas\shop".into();
    let error = Caller::Windows.outgoing(&mut Frame::Run(run)).unwrap_err();
    assert!(error
        .to_string()
        .starts_with(r"\\nas\shop: this folder is on the network"));
}

#[test]
fn every_record_of_a_job_comes_back_with_real_paths() {
    let id = Uuid::nil();
    let mut terminal = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 1, 1, 0)
        .with_hosted(HostedUsage::new("first-party"));
    terminal.refusal_detail = Some(format!("cannot open {STAND_IN}/a"));
    terminal.workspace_changes = Some(vec!["src/a.rs".into(), format!("{STAND_IN}/b")]);
    terminal.untracked_files = Some(UntrackedFiles::new(vec![format!("{STAND_IN}/c")]));
    let mut writes = IgnoredWrites::new(1);
    writes.sample_paths = vec![format!("{STAND_IN}/d")];
    terminal.ignored_writes = Some(writes);
    let manifest = ReturnManifest::new(
        id,
        3,
        vec![ReturnManifestEntry::returned(
            format!("{STAND_IN}/dist/e"),
            0,
            "",
        )],
        0,
        1,
    );
    let frames = [
        Frame::Output(Output::new(
            1,
            OutputStream::Stderr,
            BytePayload(format!("warning: {STAND_IN}/f").into_bytes()),
        )),
        Frame::Refusal(Refusal {
            job_id: Some(id),
            transfer_id: None,
            reason: RefusalReason::WorkspaceSetupFailed,
            disk_full: None,
            retry_after_ms: None,
            detail: Some(format!("mount {STAND_IN}: busy")),
        }),
        Frame::Heartbeat {
            queue_wait_ms: None,
            queue_status: Some(QueueStatus {
                state: "queued".into(),
                waiting_on: Some(format!("a job in {STAND_IN}")),
                blocker: None,
                jobs_ahead: None,
            }),
            setup: Some(SetupProgress {
                step: format!("copying {STAND_IN}"),
                elapsed_ms: 1,
            }),
        },
        Frame::ReturnResult(ReturnResult {
            job_id: id,
            seq: 2,
            returned_files: Some(vec![ReturnedFile {
                path: format!("{STAND_IN}/dist/g"),
                sha256: String::new(),
                data: String::new(),
                executable: None,
            }]),
            return_paths_failed: None,
        }),
        Frame::ReturnManifest(manifest),
        Frame::Terminal(terminal),
    ];
    for mut frame in frames {
        Caller::Windows.incoming(&mut frame).unwrap();
        if let Frame::Output(output) = &frame {
            assert_eq!(output.seq, 1);
            assert_eq!(output.bytes.0, b"warning: C:/Users/Ana/shop/f");
        }
        let json = serde_json::to_string(&frame).unwrap();
        assert!(!json.contains("win-c"), "{json}");
        // Requested files are matched with the request, so they get its exact
        // spelling; text keeps the job's separators.
        match &frame {
            Frame::ReturnResult(result) => assert_eq!(
                result.returned_files.as_ref().unwrap()[0].path,
                r"C:\Users\Ana\shop\dist\g"
            ),
            Frame::ReturnManifest(manifest) => {
                assert_eq!(manifest.files[0].path, r"C:\Users\Ana\shop\dist\e")
            }
            _ => {}
        }
    }
    let mut started = Frame::Started {
        job_id: id,
        seq: 0,
        queue_wait_ms: 0,
        started_at_ms: 1,
        path_mapping: Some(PathMapping::new("/", r"C:\m")),
    };
    Caller::Windows.incoming(&mut started).unwrap();
    assert!(matches!(
        started,
        Frame::Started {
            path_mapping: None,
            seq: 0,
            ..
        }
    ));
}

#[test]
fn on_macos_and_linux_nothing_is_changed_or_copied() {
    let bytes = format!("{STAND_IN} C:\\m\\Users\\win-c").into_bytes();
    let address = bytes.as_ptr();
    let mut frame = Frame::Output(Output::new(1, OutputStream::Stdout, BytePayload(bytes)));
    let before = frame.clone();
    Caller::Same.incoming(&mut frame).unwrap();
    assert_eq!(frame, before);
    assert!(matches!(&frame, Frame::Output(output) if output.bytes.0.as_ptr() == address));

    let mut started = Frame::Started {
        job_id: Uuid::nil(),
        seq: 0,
        queue_wait_ms: 0,
        started_at_ms: 1,
        path_mapping: Some(PathMapping::new("/", r"C:\m")),
    };
    let before = started.clone();
    Caller::Same.incoming(&mut started).unwrap();
    assert_eq!(started, before);

    let mut frame = Frame::Run(run());
    Caller::Same.outgoing(&mut frame).unwrap();
    assert_eq!(frame, Frame::Run(run()));
    assert!(matches!(
        Caller::Same.wire_path("/Users/ana/shop"),
        Ok(Cow::Borrowed("/Users/ana/shop"))
    ));
    let mut request = RunRequest::new("/w/../w", "/w/", "/w", "true");
    let before = request.clone();
    let mut returns = ["/w/./a".to_owned()];
    Caller::Same.settle(&mut request, &mut returns);
    assert_eq!((request, returns), (before, ["/w/./a".to_owned()]));
    assert_eq!(cfg!(windows), CALLER == Caller::Windows);
}

/// On a real Windows disk: canonical paths, letter case and short names.
#[cfg(windows)]
#[test]
fn the_disk_decides_the_spelling() {
    let scratch = cortexkit_test_support::ScratchDir::new("caller-paths");
    let folder = scratch.path().join("Bücher für Ana");
    std::fs::create_dir(&folder).unwrap();
    let canonical = std::fs::canonicalize(&folder).unwrap();
    let canonical = canonical.to_str().unwrap();
    assert!(canonical.starts_with(r"\\?\"), "{canonical}");
    let expected = plain(canonical);
    for spelled in [
        expected.clone(),
        expected.to_uppercase(),
        expected.replace('\\', "/"),
        canonical.to_owned(),
    ] {
        let mut request =
            RunRequest::new(spelled.clone(), spelled.clone(), spelled.clone(), "true");
        let mut returns = [format!("{spelled}/out.txt")];
        CALLER.settle(&mut request, &mut returns);
        assert_eq!(request.workspace_key, expected);
        assert_eq!(request.cwd, expected);
        assert_eq!(returns, [format!(r"{expected}\out.txt")]);
        assert!(std::path::Path::new(&request.workspace_key).is_dir());
    }
    assert_eq!(real_path(&stand_in(&expected).unwrap()).unwrap(), expected);
}
