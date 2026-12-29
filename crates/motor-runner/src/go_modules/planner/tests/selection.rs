use super::*;

const V: &str = "v1.0.0";
const NEW: &str = "v1.1.0";
const X: &str = "example.org/x";
const Y: &str = "example.org/y";
const Z: &str = "example.org/z";

fn manifest(path: &str, go: &str, edges: &[(&str, &str)]) -> String {
    let mut body = format!("module {path}\ngo {go}\n");
    for (dep, version) in edges {
        body.push_str(&format!("require {dep} {version}\n"));
    }
    body
}

fn run(
    files: &[(&str, &str)],
    metadata: impl Fn(&Request) -> String,
    warnings: &[Advisory],
) -> Vec<(super::super::RequestKind, String, String)> {
    let repo = Repo::new(files);
    let control = control(&|| Ok(()));
    let mut plan = Planner::new(&control, repo.reader(&control), Path::new("")).unwrap();
    let mut requests = Vec::new();
    while let Some(req) = plan.next_request().unwrap() {
        if req.kind != Zip {
            plan.complete_mod(&req, Some(metadata(&req).as_bytes()))
                .unwrap();
        }
        requests.push((req.kind, req.pin.path, req.pin.version));
    }
    assert_eq!(
        plan.advisories().iter().copied().collect::<Vec<_>>(),
        warnings
    );
    requests
}

#[test]
fn workspace_upgrade_loads_the_new_roots_own_minima() {
    let main = manifest("m", "1.20", &[(X, V), (Y, V), (Z, V)]);
    let sums = [pin(X, V), pin(Y, V), pin(Z, V), pin(X, NEW), pin(Y, NEW)].concat();
    let got = run(
        &[("go.work", "use .\n"), ("go.mod", &main), ("go.sum", &sums)],
        |req| {
            let edge = match (req.pin.path.as_str(), req.pin.version.as_str()) {
                (Z, V) => vec![(X, NEW)],
                (X, NEW) => vec![(Y, NEW)],
                _ => vec![],
            };
            manifest(&req.pin.path, "1.20", &edge)
        },
        &[],
    );
    assert_requests(
        got,
        &[
            (Mod, X, V),
            (Mod, Y, V),
            (Mod, Z, V),
            (Mod, X, NEW),
            (Mod, Y, NEW),
            (Zip, X, NEW),
            (Zip, Y, NEW),
            (Zip, Z, V),
        ],
    );
}

#[test]
fn workspace_pruning_starts_at_each_member_not_the_leaf() {
    for legacy in [true, false] {
        let main = manifest("m", if legacy { "1.16" } else { "1.20" }, &[(X, V)]);
        let sums = [pin(X, V), pin(Y, V), pin(Z, V)].concat();
        let got = run(
            &[("go.work", "use .\n"), ("go.mod", &main), ("go.sum", &sums)],
            |req| match req.pin.path.as_str() {
                X => manifest(X, "1.20", &[(Y, V)]),
                Y => manifest(Y, if legacy { "1.20" } else { "1.16" }, &[(Z, V)]),
                _ => manifest(Z, "1.20", &[]),
            },
            &[],
        );
        if legacy {
            assert_requests(
                got,
                &[
                    (Mod, X, V),
                    (Mod, Y, V),
                    (Mod, Z, V),
                    (Zip, X, V),
                    (Zip, Y, V),
                    (Zip, Z, V),
                ],
            )
        } else {
            assert_requests(got, &[(Mod, X, V), (Mod, Y, V), (Zip, X, V), (Zip, Y, V)])
        }
    }
}

#[test]
fn local_legacy_dependency_needs_only_the_older_metadata() {
    for old in [true, false] {
        let main =
            manifest("m", "1.20", &[(X, V), (Y, NEW)]) + "replace example.org/x => ./local\n";
        let local = manifest(X, if old { "1.16" } else { "1.20" }, &[(Y, V)]);
        let sums = pin(Y, NEW) + &format!("{Y} {V}/go.mod {H1}\n");
        let got = run(
            &[
                ("go.mod", &main),
                ("go.sum", &sums),
                ("local/go.mod", &local),
            ],
            |_| manifest(Y, "1.20", &[]),
            &[],
        );
        if old {
            assert_requests(got, &[(Mod, Y, NEW), (Mod, Y, V), (Zip, Y, NEW)])
        } else {
            assert_requests(got, &[(Mod, Y, NEW), (Zip, Y, NEW)])
        }
    }
}

#[test]
fn historical_project_names_stay_private_even_with_checksums() {
    let main = manifest(X, "1.20", &[(Y, V)]);
    let sums = pin(Y, V) + &pin(X, V);
    let got = run(
        &[("go.mod", &main), ("go.sum", &sums)],
        |_| manifest(Y, "1.16", &[(X, V)]),
        &[Advisory::PrivateProject],
    );
    assert_requests(got, &[(Mod, Y, V), (Zip, Y, V)]);
}

#[test]
fn a_missing_member_leaves_the_workspace_names_unknown() {
    let main = manifest(X, "1.20", &[(Y, V)]);
    let got = run(
        &[
            ("go.work", "use .\nuse ./absent\n"),
            ("go.mod", &main),
            ("go.sum", &pin(Y, V)),
        ],
        |_| manifest(Y, "1.20", &[]),
        &[Advisory::LocalUnavailable],
    );
    assert!(got.is_empty());
}

#[test]
fn a_transitive_workspace_reference_does_not_disclose_a_member() {
    let main = manifest(X, "1.20", &[(Y, V)]);
    let member = manifest(Z, "1.20", &[]);
    let got = run(
        &[
            ("go.work", "use .\nuse ./other\n"),
            ("go.mod", &main),
            ("other/go.mod", &member),
            ("go.sum", &(pin(Y, V) + &pin(Z, V))),
        ],
        |_| manifest(Y, "1.20", &[(Z, V)]),
        &[Advisory::PrivateProject],
    );
    assert_requests(got, &[(Mod, Y, V), (Zip, Y, V)]);
}

#[test]
fn an_invalid_effective_pin_is_rejected_before_authorization() {
    let bad = "example.org/lib/v2";
    let main =
        manifest(X, "1.20", &[(Y, V)]) + "replace example.org/y => example.org/lib/v2 v1.0.0\n";
    let got = run(
        &[("go.mod", &main), ("go.sum", &pin(bad, V))],
        |_| unreachable!(),
        &[Advisory::RejectedName],
    );
    assert!(got.is_empty());
}

#[test]
fn verification_cap_does_not_cancel_known_standalone_archives() {
    let main = manifest("m", "1.20", &[(X, V), (Y, V)]);
    let mut sums = pin(X, V) + &pin(Y, V);
    let mut body = manifest(X, "1.16", &[]);
    for i in 0..512 {
        body.push_str(&format!("require example.org/p{i} {V}\n"));
        sums.push_str(&format!("example.org/p{i} {V}/go.mod {H1}\n"));
    }
    let got = run(
        &[("go.mod", &main), ("go.sum", &sums)],
        |req| {
            if req.pin.path == X {
                body.clone()
            } else {
                manifest(&req.pin.path, "1.20", &[])
            }
        },
        &[Advisory::PlanningLimit],
    );
    assert_requests(got, &[(Mod, X, V), (Mod, Y, V), (Zip, X, V), (Zip, Y, V)]);

    // The limit stops graph expansion, not validation of remaining direct dependencies.
    let got = run(
        &[("go.mod", &main), ("go.sum", &sums)],
        |req| {
            if req.pin.path == X {
                body.clone()
            } else {
                manifest(Z, "1.20", &[])
            }
        },
        &[Advisory::UnsupportedGraph, Advisory::PlanningLimit],
    );
    assert_requests(got, &[(Mod, X, V), (Mod, Y, V), (Zip, X, V)]);
}

#[test]
fn a_wrong_module_identity_authorizes_neither_archive_nor_children() {
    let main = manifest("m", "1.16", &[(X, V)]);
    let sums = pin(X, V) + &pin(Z, V);
    for bad in [manifest(Y, "1.16", &[(Z, V)]), format!("require {Z} {V}\n")] {
        let got = run(
            &[("go.mod", &main), ("go.sum", &sums)],
            |_| bad.clone(),
            &[Advisory::UnsupportedGraph],
        );
        assert_requests(got, &[(Mod, X, V)]);
    }
}
