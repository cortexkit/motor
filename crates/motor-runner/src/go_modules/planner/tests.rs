use super::{Advisory, Planner, Request, RequestKind::*};
mod selection;
use crate::go_modules::{
    input_tests::{control, Repo},
    InputError,
};
use std::{
    io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

const H1: &str = "h1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const OTHER_H1: &str = "h1://////////////////////////////////////////8=";
const MODERN: &[u8] = b"go 1.24\n";

fn complete(
    plan: &mut Planner<'_>,
    request: &Request,
    directives: Option<&[u8]>,
) -> Result<(), InputError> {
    let bytes = directives.map(|tail| {
        let mut bytes = format!("module {}\n", request.pin.path).into_bytes();
        bytes.extend_from_slice(tail);
        bytes
    });
    plan.complete_mod(request, bytes.as_deref())
}

fn pin(path: &str, version: &str) -> String {
    format!("{path} {version} {H1}\n{path} {version}/go.mod {H1}\n")
}

fn expect(req: &Request, kind: super::RequestKind, path: &str, version: &str) {
    assert_eq!(
        (req.kind, req.pin.path.as_str(), req.pin.version.as_str()),
        (kind, path, version)
    );
    assert_eq!(req.h1, H1);
}

fn next(plan: &mut Planner<'_>) -> Request {
    plan.next_request().unwrap().expect("missing request")
}

fn drain(
    plan: &mut Planner<'_>,
    mut metadata: impl FnMut(&Request) -> Option<&'static [u8]>,
) -> Vec<(super::RequestKind, String, String)> {
    let mut requests = Vec::new();
    while let Some(req) = plan.next_request().unwrap() {
        assert_eq!(req.h1, H1);
        if req.kind != Zip {
            complete(plan, &req, metadata(&req)).unwrap();
        }
        requests.push((req.kind, req.pin.path, req.pin.version));
    }
    requests
}

fn assert_requests(
    got: Vec<(super::RequestKind, String, String)>,
    expected: &[(super::RequestKind, &str, &str)],
) {
    assert_eq!(
        got.iter()
            .map(|(kind, path, version)| (*kind, path.as_str(), version.as_str()))
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn absent_stdlib_and_vendored_projects_issue_no_requests() {
    let control = control(&|| Ok(()));
    for (files, cwd) in [
        (
            vec![
                ("app/main.go", "package main"),
                ("other/go.mod", "not selected"),
            ],
            "app",
        ),
        (
            vec![
                (
                    "go.mod",
                    "module m\ngo 1.24\nreplace github.com/org/unused => ../escape\n",
                ),
                ("go.sum", &pin("github.com/org/stale", "v1.0.0")),
            ],
            "",
        ),
        (
            vec![
                ("go.mod", "not parsed when vendored"),
                ("vendor/modules.txt", ""),
            ],
            "",
        ),
    ] {
        let repo = Repo::new(&files);
        let mut plan = Planner::new(&control, repo.reader(&control), Path::new(cwd)).unwrap();
        assert_requests(drain(&mut plan, |_| unreachable!()), &[]);
        assert!(plan.advisories().is_empty());
    }
}

#[test]
fn modern_requires_only_reachable_full_pins_including_indirects() {
    let control = control(&|| Ok(()));
    let direct = "github.com/Owner/main";
    let indirect = "golang.org/x/net";
    let v = "v0.0.0-20240102123456-0123456789ab";
    let main = format!("module m\ngo 1.17\ntool github.com/org/cmd\nrequire (\n {direct} {v}\n {indirect} v0.21.0 // indirect\n github.com/org/nozip v1.0.0\n github.com/org/nomod v1.0.0\n github.com/org/conflict v1.0.0\n github.com/org/modconflict v1.0.0\n github.com/org/excluded v1.0.0\n golang.org/toolchain v0.0.1\n)\nexclude github.com/org/excluded v1.0.0\n");
    let sum = format!("{}{}{}{}{}{}{}{}github.com/org/nozip v1.0.0/go.mod {H1}\ngithub.com/org/nomod v1.0.0 {H1}\ngithub.com/org/conflict v1.0.0 {OTHER_H1}\ngithub.com/org/modconflict v1.0.0/go.mod {OTHER_H1}\n", pin(direct, v), pin(indirect, "v0.21.0"), pin(indirect, "v0.1.0"), pin("github.com/org/conflict", "v1.0.0"), pin("github.com/org/modconflict", "v1.0.0"), pin("github.com/org/excluded", "v1.0.0"), pin("golang.org/toolchain", "v0.0.1"), pin("github.com/org/stale", "v1.0.0"));
    let repo = Repo::new(&[
        ("app/go.mod", &main),
        ("app/go.sum", &sum),
        ("app/sub/file", ""),
    ]);
    let mut plan = Planner::new(&control, repo.reader(&control), Path::new("app/sub")).unwrap();
    assert!(!plan.graph_mode());
    let first = next(&mut plan);
    expect(&first, Mod, direct, v);
    assert_eq!(
        (first.escaped.path.as_str(), first.escaped.version.as_str()),
        ("github.com/!owner/main", v)
    );
    complete(
        &mut plan,
        &first,
        Some(b"go 1.17\nrequire github.com/org/stale v1.0.0\n"),
    )
    .unwrap();
    assert_requests(
        drain(&mut plan, |_| Some(MODERN)),
        &[
            (Mod, indirect, "v0.21.0"),
            (Zip, direct, v),
            (Zip, indirect, "v0.21.0"),
        ],
    );
    assert_eq!(
        plan.advisories().iter().copied().collect::<Vec<_>>(),
        [Advisory::MissingOrConflictingSum]
    );
}

#[test]
fn local_replacement_contributes_no_policy_or_sums_and_cannot_fallback() {
    let control = control(&|| Ok(()));
    let x = "github.com/org/x";
    let y = "github.com/org/y";
    let z = "github.com/org/z";
    let missing = "github.com/org/escape";
    let v = "v1.0.0";
    let main = format!("module m\ngo 1.24\nrequire {x} {v}\nrequire {missing} {v}\nreplace {x} => ./x\nreplace {missing} => ../escape\n");
    let local = format!(
        "module {x}\nrequire {x} {v}\nrequire {y} {v}\nreplace {y} => {z} {v}\nexclude {y} {v}\n"
    );
    let local_sums = pin(y, v);
    for with_main_sum in [true, false] {
        let mut sum = format!("{}{}{}", pin(x, v), pin(z, v), pin(missing, v));
        if with_main_sum {
            sum.push_str(&pin(y, v));
        }
        let repo = Repo::new(&[
            ("go.mod", &main),
            ("go.sum", &sum),
            ("x/go.mod", &local),
            ("x/go.sum", &local_sums),
        ]);
        let mut plan = Planner::new(&control, repo.reader(&control), Path::new("")).unwrap();
        let requests = drain(&mut plan, |_| Some(MODERN));
        if with_main_sum {
            assert_requests(requests, &[(Mod, y, v), (Zip, y, v)]);
        } else {
            assert_requests(requests, &[]);
        }
        assert_eq!(
            plan.advisories().iter().copied().collect::<Vec<_>>(),
            if with_main_sum {
                vec![Advisory::LocalUnavailable]
            } else {
                vec![
                    Advisory::LocalUnavailable,
                    Advisory::MissingOrConflictingSum,
                ]
            }
        );
    }
}

#[test]
fn workspace_uses_member_and_work_sums_selects_highest_and_shadows_replacements() {
    let control = control(&|| Ok(()));
    let dep = "github.com/org/dep";
    let logical = "github.com/org/logical";
    let exact = "github.com/org/exact";
    let wild = "github.com/org/wild";
    let excluded = "github.com/org/excluded";
    let v = "v1.0.0";
    let work = format!("go 1.24\nuse (\n ./a\n ./b\n)\nreplace {logical} => {wild} {v}\nreplace {logical} {v} => {exact} {v}\n");
    let a = format!("module m/a\ngo 1.24\nrequire {dep} v1.9.0\nrequire {logical} {v}\nrequire m/b {v}\nexclude {excluded} {v}\nreplace {logical} {v} => github.com/org/shadowed {v}\n");
    let b = format!("module m/b\ngo 1.24\nrequire {dep} v1.10.0\nrequire {logical} v1.1.0\nrequire {excluded} {v}\nrequire m/b {v}\nreplace {logical} {v} => github.com/org/also-shadowed {v}\n");
    let work_sums = format!(
        "{}{}{}{}{}",
        pin(exact, v),
        pin(wild, v),
        pin(logical, v),
        pin(excluded, v),
        pin("github.com/org/shadowed", v)
    );
    let repo = Repo::new(&[
        ("go.work", &work),
        ("go.work.sum", &work_sums),
        ("a/go.mod", &a),
        ("a/go.sum", &format!("{dep} v1.9.0/go.mod {H1}\n")),
        ("a/vendor/modules.txt", ""),
        ("b/go.mod", &b),
        ("b/go.sum", &pin(dep, "v1.10.0")),
        ("go.mod", "not an explicit member"),
    ]);
    let mut plan = Planner::new(&control, repo.reader(&control), Path::new("a")).unwrap();
    assert!(plan.graph_mode());
    assert_requests(
        drain(&mut plan, |_| Some(MODERN)),
        &[
            (Mod, dep, "v1.9.0"),
            (Mod, exact, v),
            (Mod, dep, "v1.10.0"),
            (Mod, wild, v),
            (Zip, dep, "v1.10.0"),
            (Zip, wild, v),
        ],
    );
    assert!(plan.advisories().is_empty());
}

#[test]
fn all_unshadowed_member_replacement_conflicts_are_checked_before_requests() {
    let control = control(&|| Ok(()));
    let v = "v1.0.0";
    let dep = "github.com/org/dep";
    let a = format!("module m/a\ngo 1.24\nrequire {dep} {v}\nreplace local/unused => ../shared\n");
    for (b_replace, work_replace, conflict) in [
        ("local/unused v1.0.0 => ./different", "", true),
        (
            "local/unused v1.0.0 => ./different",
            "replace local/unused v1.0.0 => ../not-read\n",
            false,
        ),
        (
            "local/unused => ./different",
            "replace local/unused v1.0.0 => ../not-read\n",
            true,
        ),
        (
            "local/unused => ./different",
            "replace local/unused => ../not-read\n",
            false,
        ),
        ("local/unused v1.0.0 => ../../shared", "", false),
    ] {
        let b = format!("module m/b\nreplace {b_replace}\n");
        let work = format!("use (\n ./a\n ./nested/b\n)\n{work_replace}");
        let repo = Repo::new(&[
            ("go.work", &work),
            ("a/go.mod", &a),
            ("nested/b/go.mod", &b),
            ("a/go.sum", &pin(dep, v)),
        ]);
        let plan = Planner::new(&control, repo.reader(&control), Path::new(""));
        if conflict {
            assert!(
                matches!(plan, Err(InputError::Syntax)),
                "{b_replace}; {work_replace}"
            );
        } else {
            let mut plan = plan.unwrap();
            assert_requests(
                drain(&mut plan, |_| Some(MODERN)),
                &[(Mod, dep, v), (Zip, dep, v)],
            );
            assert!(plan.advisories().is_empty());
        }
    }
}

#[test]
fn graph_versions_follow_go_order_and_do_not_use_a_lower_pin_for_an_unpinned_selection() {
    let control = control(&|| Ok(()));
    let pre = "github.com/org/pre";
    let pseudo = "github.com/org/pseudo";
    let unpinned = "github.com/org/unpinned";
    let early = "v0.0.0-20240102123456-0123456789ab";
    let late = "v0.0.0-20250102123456-0123456789ab";
    let a = format!("module a\nrequire {pre} v1.0.0-RC.9\nrequire {pseudo} {early}\nrequire {unpinned} v1.9.0\n");
    let b = format!("module b\nrequire {pre} v1.0.0-RC.10\nrequire {pseudo} {late}\nrequire {unpinned} v1.10.0\n");
    let sum = format!(
        "{}{}{}{}{}",
        pin(pre, "v1.0.0-RC.9"),
        pin(pre, "v1.0.0-RC.10"),
        pin(pseudo, early),
        pin(pseudo, late),
        pin(unpinned, "v1.9.0")
    );
    let repo = Repo::new(&[
        ("go.work", "use (\n ./a\n ./b\n)\n"),
        ("a/go.mod", &a),
        ("b/go.mod", &b),
        ("go.work.sum", &sum),
    ]);
    let mut plan = Planner::new(&control, repo.reader(&control), Path::new("")).unwrap();
    assert_requests(
        drain(&mut plan, |_| Some(MODERN)),
        &[
            (Mod, pre, "v1.0.0-RC.9"),
            (Mod, pseudo, early),
            (Mod, unpinned, "v1.9.0"),
            (Mod, pre, "v1.0.0-RC.10"),
            (Mod, pseudo, late),
            (Zip, pre, "v1.0.0-RC.10"),
            (Zip, pseudo, late),
        ],
    );
    assert_eq!(
        plan.advisories().iter().copied().collect::<Vec<_>>(),
        [Advisory::MissingOrConflictingSum]
    );
}

#[test]
fn historical_main_follows_full_verified_closure_with_only_main_policy() {
    let control = control(&|| Ok(()));
    let v = "v1.0.0";
    let x = "github.com/org/x";
    let y = "github.com/org/y";
    let z = "github.com/org/z";
    let sum = format!(
        "{}{}{}{}",
        pin(x, v),
        pin(y, v),
        pin(z, v),
        pin("github.com/org/stale", v)
    );
    for go in ["", "go 1.16\n"] {
        let main = format!("module github.com/org/self\n{go}require {x} {v}\n");
        let repo = Repo::new(&[("go.mod", &main), ("go.sum", &sum)]);
        let mut plan = Planner::new(&control, repo.reader(&control), Path::new("")).unwrap();
        assert!(plan.graph_mode());
        assert_requests(
            drain(&mut plan, |req| {
                Some(match req.pin.path.as_str() {
            "github.com/org/x" => b"go 1.24\nrequire github.com/org/y v1.0.0\nreplace github.com/org/y => github.com/org/stale v1.0.0\nexclude github.com/org/y v1.0.0\n",
            "github.com/org/y" => b"go 1.24\nrequire github.com/org/z v1.0.0\n",
            "github.com/org/z" => b"require github.com/org/x v1.0.0\nrequire github.com/org/self v1.0.0\n",
            _ => panic!("unexpected metadata request"),
        })
            }),
            &[
                (Mod, x, v),
                (Mod, y, v),
                (Mod, z, v),
                (Zip, x, v),
                (Zip, y, v),
                (Zip, z, v),
            ],
        );
        assert_eq!(
            plan.advisories().iter().copied().collect::<Vec<_>>(),
            [Advisory::PrivateProject]
        );
    }
}

#[test]
fn delayed_unpruning_replays_verified_metadata_once_and_blocks_zip_until_settled() {
    let control = control(&|| Ok(()));
    let v = "v1.0.0";
    let a = "github.com/org/a";
    let b = "github.com/org/b";
    let c = "github.com/org/c";
    let d = "github.com/org/d";
    let legacy = "github.com/org/legacy";
    let pruned = "github.com/org/pruned";
    let leaf = "github.com/org/leaf";
    let main = format!("module m\ngo 1.20\nrequire {a} {v}\nrequire {b} {v}\n");
    let mut sum = [a, b, c, d, legacy, leaf]
        .iter()
        .map(|p| pin(p, v))
        .collect::<String>();
    sum.push_str(&format!("{pruned} {v}/go.mod {H1}\n"));
    let repo = Repo::new(&[("go.work", "use .\n"), ("go.mod", &main), ("go.sum", &sum)]);
    for replay_ok in [true, false] {
        let mut plan = Planner::new(&control, repo.reader(&control), Path::new("")).unwrap();
        let a_req = next(&mut plan);
        let b_req = next(&mut plan);
        expect(&a_req, Mod, a, v);
        expect(&b_req, Mod, b, v);
        complete(
            &mut plan,
            &b_req,
            Some(b"go 1.16\nrequire github.com/org/legacy v1.0.0\n"),
        )
        .unwrap();
        assert!(plan.next_request().unwrap().is_none());
        assert!(matches!(
            plan.complete_mod(&b_req, Some(MODERN)),
            Err(InputError::UnexpectedCompletion)
        ));
        complete(
            &mut plan,
            &a_req,
            Some(
                b"go 1.24\nrequire github.com/org/c v1.0.0\nrequire github.com/org/pruned v1.0.0\n",
            ),
        )
        .unwrap();
        let c_req = next(&mut plan);
        let pruned_req = next(&mut plan);
        let legacy_req = next(&mut plan);
        expect(&c_req, Mod, c, v);
        expect(&pruned_req, Mod, pruned, v);
        expect(&legacy_req, Mod, legacy, v);
        let c_mod = b"go 1.24\nrequire github.com/org/d v1.0.0\n";
        complete(&mut plan, &c_req, Some(c_mod)).unwrap();
        complete(
            &mut plan,
            &pruned_req,
            Some(b"go 1.24\nrequire github.com/org/leaf v1.0.0\n"),
        )
        .unwrap();
        assert!(plan.next_request().unwrap().is_none());
        complete(
            &mut plan,
            &legacy_req,
            Some(b"require github.com/org/c v1.0.0\nrequire github.com/org/c v1.0.0\n"),
        )
        .unwrap();
        let replay = next(&mut plan);
        expect(&replay, ReplayMod, c, v);
        assert!(plan.next_request().unwrap().is_none());
        assert!(matches!(
            plan.complete_mod(&c_req, Some(c_mod)),
            Err(InputError::UnexpectedCompletion)
        ));
        complete(&mut plan, &replay, replay_ok.then_some(c_mod.as_slice())).unwrap();
        let requests = drain(&mut plan, |_| Some(MODERN));
        if replay_ok {
            assert_requests(
                requests,
                &[
                    (Mod, d, v),
                    (Zip, a, v),
                    (Zip, b, v),
                    (Zip, c, v),
                    (Zip, d, v),
                    (Zip, legacy, v),
                ],
            );
            assert!(
                plan.advisories().is_empty(),
                "metadata-only pins need no ZIP checksum"
            );
        } else {
            assert_requests(requests, &[(Zip, a, v), (Zip, b, v), (Zip, legacy, v)]);
            assert_eq!(
                plan.advisories().iter().copied().collect::<Vec<_>>(),
                [Advisory::UnsupportedGraph]
            );
        }
    }
}

#[test]
fn failed_or_unparseable_metadata_does_not_authorize_children_or_zip() {
    let control = control(&|| Ok(()));
    let bad = "github.com/org/bad";
    let failed = "github.com/org/failed";
    let good = "github.com/org/good";
    let partial = "github.com/org/partial";
    let conflict = "github.com/org/conflict";
    let v = "v1.0.0";
    let main = format!("module m\nrequire {bad} {v}\nrequire {failed} {v}\nrequire {good} {v}\nrequire {partial} {v}\nrequire {conflict} {v}\n");
    let sum = format!(
        "{}{}{}{}{}{}{partial} {v}/go.mod {H1}\n{conflict} {v}/go.mod {OTHER_H1}\n",
        pin(bad, v),
        pin(failed, v),
        pin(good, v),
        pin("github.com/org/child", v),
        pin("github.com/org/blocked", v),
        pin(conflict, v)
    );
    let repo = Repo::new(&[("go.mod", &main), ("go.sum", &sum)]);
    let mut plan = Planner::new(&control, repo.reader(&control), Path::new("")).unwrap();
    assert_requests(
        drain(&mut plan, |req| match req.pin.path.as_str() {
            "github.com/org/bad" => Some(b"require github.com/org/child v1.0.0\nrequire (\n"),
            "github.com/org/failed" => None,
            "github.com/org/good" => Some(
                b"require git.team.internal/lib v1.0.0\nrequire github.com/org/partial v1.0.0\n",
            ),
            "github.com/org/partial" => Some(MODERN),
            _ => panic!("unexpected request"),
        }),
        &[
            (Mod, bad, v),
            (Mod, failed, v),
            (Mod, good, v),
            (Mod, partial, v),
            (Zip, good, v),
        ],
    );
    assert_eq!(
        plan.advisories().iter().copied().collect::<Vec<_>>(),
        [
            Advisory::RejectedName,
            Advisory::MissingOrConflictingSum,
            Advisory::UnsupportedGraph
        ]
    );
}

#[test]
fn effective_name_policy_and_alias_dedup_precede_requests() {
    let control = control(&|| Ok(()));
    let v = "v1.0.0";
    let public = "corp-tools.org/local/example";
    let mut main = format!("module github.com/org/self\ngo 1.24\nrequire github.com/org/self {v}\nrequire {public} {v}\nrequire github.com/org/alias {v}\nrequire github.com/org/replaced {v}\nreplace github.com/org/alias => {public} {v}\nreplace github.com/org/replaced => git.corp/lib {v}\n");
    let mut sum = [
        public,
        "github.com/org/self",
        "github.com/org/alias",
        "github.com/org/replaced",
    ]
    .iter()
    .map(|p| pin(p, v))
    .collect::<String>();
    for host in [
        "git.local",
        "git.LOCALHOST",
        "git.team.internal",
        "git.intranet",
        "git.lan",
        "git.corp",
        "git.home",
        "git.home.arpa",
        "git.private",
        "git.test",
        "git.invalid",
        "git.example",
        "127.0.0.1",
        "[::1]",
        "single",
        "home.arpa",
    ] {
        let path = format!("{host}/lib");
        main.push_str(&format!("require \"{path}\" {v}\n"));
        sum.push_str(&pin(&path, v));
    }
    for path in [
        "https://github.com/x",
        "github.com/x%2fy",
        "C:/github.com/x",
        "github.com/x?y",
        "github.com/x@y",
        "github.com/AUX.go",
        "github.com/x:y",
        "github.com/x.",
        "github.com/../lib",
        "github.com//lib",
        "github.com/x/@v",
    ] {
        main.push_str(&format!("require \"{path}\" {v}\n"));
        sum.push_str(&pin(path, v));
    }
    let repo = Repo::new(&[("go.mod", &main), ("go.sum", &sum)]);
    let mut plan = Planner::new(&control, repo.reader(&control), Path::new("")).unwrap();
    assert_requests(
        drain(&mut plan, |_| Some(MODERN)),
        &[(Mod, public, v), (Zip, public, v)],
    );
    assert_eq!(
        plan.advisories().iter().copied().collect::<Vec<_>>(),
        [Advisory::RejectedName]
    );
}

#[test]
fn remote_pin_limit_is_checked_before_first_request_and_again_during_graph() {
    let control = control(&|| Ok(()));
    let mut sum = String::new();
    let mut overflow = String::from("go 1.24\n");
    let root = "github.com/org/p000";
    let late = "github.com/org/p001";
    let v = "v1.0.0";
    for i in 0..=super::MAX_PINS {
        let dep = format!("github.com/org/p{i:03}");
        sum.push_str(&pin(&dep, v));
        overflow.push_str(&format!("require {dep} {v}\n"));
    }
    let explicit = format!("module m\n{overflow}");
    let repo = Repo::new(&[("go.mod", &explicit), ("go.sum", &sum)]);
    assert!(matches!(
        Planner::new(&control, repo.reader(&control), Path::new("")),
        Err(InputError::Limit)
    ));

    let main = format!("module m\nrequire {root} {v}\nrequire {late} {v}\n");
    let repo = Repo::new(&[("go.mod", &main), ("go.sum", &sum)]);
    let mut plan = Planner::new(&control, repo.reader(&control), Path::new("")).unwrap();
    let first = next(&mut plan);
    let delayed = next(&mut plan);
    expect(&first, Mod, root, v);
    expect(&delayed, Mod, late, v);
    complete(&mut plan, &delayed, Some(MODERN)).unwrap();
    assert!(plan.next_request().unwrap().is_none());
    complete(&mut plan, &first, Some(overflow.as_bytes())).unwrap();
    assert_requests(drain(&mut plan, |_| unreachable!()), &[]);
    assert_eq!(
        plan.advisories().iter().copied().collect::<Vec<_>>(),
        [Advisory::PlanningLimit]
    );

    let mut plan = Planner::new(&control, repo.reader(&control), Path::new("")).unwrap();
    let first = next(&mut plan);
    let delayed = next(&mut plan);
    expect(&first, Mod, root, v);
    expect(&delayed, Mod, late, v);
    let exactly_at_limit = overflow.rsplit_once("require ").unwrap().0;
    complete(&mut plan, &first, Some(exactly_at_limit.as_bytes())).unwrap();
    for i in 2..super::MAX_PINS {
        let req = next(&mut plan);
        expect(&req, Mod, &format!("github.com/org/p{i:03}"), v);
        // The delayed request keeps the completion window from draining. Let it
        // settle once three later completions have filled the window.
        complete(&mut plan, &req, Some(MODERN)).unwrap();
        if i == 4 {
            assert!(plan.next_request().unwrap().is_none());
            complete(&mut plan, &delayed, Some(MODERN)).unwrap();
        }
    }
    for i in 0..super::MAX_PINS {
        expect(&next(&mut plan), Zip, &format!("github.com/org/p{i:03}"), v);
    }
    assert!(plan.next_request().unwrap().is_none());
    assert!(plan.advisories().is_empty());
}

#[test]
fn cancellation_stops_metadata_and_requests_without_a_planner_advisory() {
    let stopped = AtomicBool::new(false);
    let stop = || {
        if stopped.load(Ordering::SeqCst) {
            Err(io::Error::new(io::ErrorKind::Interrupted, "test cancelled"))
        } else {
            Ok(())
        }
    };
    let control = control(&stop);
    let path = "github.com/org/dep";
    let v = "v1.0.0";
    let repo = Repo::new(&[
        ("go.mod", &format!("module m\nrequire {path} {v}\n")),
        ("go.sum", &pin(path, v)),
    ]);
    let mut plan = Planner::new(&control, repo.reader(&control), Path::new("")).unwrap();
    let req = next(&mut plan);
    expect(&req, Mod, path, v);
    stopped.store(true, Ordering::SeqCst);
    assert!(matches!(
        plan.complete_mod(&req, Some(MODERN)),
        Err(InputError::Stopped(_))
    ));
    assert!(matches!(plan.next_request(), Err(InputError::Stopped(_))));
    assert!(plan.advisories().is_empty());
}
