use std::{
    collections::BTreeMap,
    fs,
    io::{Cursor, Read, Write},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_test_support::ScratchDir;
use reqwest::{StatusCode, Url};
use sha2::{Digest, Sha256};

use super::{super::input_tests::Repo, *};
use crate::go_modules::{name, transfer::Response};

mod stopping;

const VERSION: &str = "v1.0.0";
const A: &str = "github.com/Owner/a";
const B: &str = "github.com/org/b";
const MOD: &str = "go 1.24\n";
fn description(module: &str, body: &str) -> String {
    format!("module {module}\n{body}")
}
const CONTENT: &[u8] = b"package fixture\n";
const PROXY: &str = "https://proxy.golang.org/";
const SIGNED: &str = "https://storage.googleapis.com/proxy-golang-org-prod/object?Expires=10&Signature=secret%2Bquery&GoogleAccessId=identity";

type Handler = Box<dyn Fn(Duration) -> Result<Reply, Problem> + Send + Sync>;

#[derive(Default)]
struct Fake {
    routes: BTreeMap<String, Handler>,
    calls: Mutex<Vec<String>>,
}

impl Fake {
    fn route(
        &mut self,
        url: impl Into<String>,
        handler: impl Fn(Duration) -> Result<Reply, Problem> + Send + Sync + 'static,
    ) {
        assert!(self.routes.insert(url.into(), Box::new(handler)).is_none());
    }

    fn mod_ok(&mut self, module: &str, content: &str) {
        let content = description(module, content).into_bytes();
        self.route(url(module, "mod"), move |_| Ok(Reply::ok(content.clone())));
    }

    fn zip_ok(&mut self, module: &str) {
        let bytes = zip(module);
        self.route(url(module, "zip"), move |_| Ok(Reply::ok(bytes.clone())));
    }

    fn assert_calls(&self, expected: &[String]) {
        let mut actual = self.calls.lock().unwrap().clone();
        let mut expected = expected.to_vec();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
    }
}

impl Transport for &Fake {
    fn get(&self, url: Url, wait: Duration) -> Result<impl Response, Problem> {
        self.calls.lock().unwrap().push(url.to_string());
        self.routes
            .get(url.as_str())
            .unwrap_or_else(|| panic!("unexpected fixture destination: {url}"))(wait)
    }
}

struct Reply {
    status: StatusCode,
    location: Option<String>,
    body: Box<dyn io::Read>,
}

impl Reply {
    fn ok(bytes: Vec<u8>) -> Self {
        Self::body(Cursor::new(bytes))
    }

    fn body(body: impl Read + 'static) -> Self {
        Self {
            status: StatusCode::OK,
            location: None,
            body: Box::new(body),
        }
    }

    fn redirect(location: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FOUND,
            location: Some(location.into()),
            ..Self::ok(vec![])
        }
    }
}

impl Read for Reply {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.body.read(buf)
    }
}

impl Response for Reply {
    fn status(&self) -> StatusCode {
        self.status
    }
    fn location(&self) -> Option<&str> {
        self.location.as_deref()
    }
    fn content_length(&self) -> Option<u64> {
        None // Exercise actual reads, not only declared lengths.
    }
}

struct Fixture {
    repo: Repo,
    home: ScratchDir,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        Self {
            repo: Repo::new(files),
            home: ScratchDir::new("go-proxy-fixture"),
        }
    }

    fn ordinary(modules: &[(&str, &str)]) -> Self {
        Self::project(
            false,
            modules,
            &modules
                .iter()
                .map(|(name, body)| (*name, *body, true))
                .collect::<Vec<_>>(),
        )
    }

    fn project(workspace: bool, roots: &[(&str, &str)], pins: &[(&str, &str, bool)]) -> Self {
        let mut manifest = String::from("module main\ngo 1.24\n");
        for (module, _) in roots {
            manifest.push_str(&format!("require {module} {VERSION}\n"));
        }
        let sums = pins
            .iter()
            .map(|(module, body, full)| pin(module, body, *full))
            .collect::<String>();
        let mut files = vec![("go.mod", manifest.as_str()), ("go.sum", sums.as_str())];
        if workspace {
            files.push(("go.work", "go 1.24\nuse .\n"));
        }
        Self::new(&files)
    }

    fn run(&self, fake: &Fake) -> Outcome {
        self.controlled(
            fake,
            &super::super::input_tests::control(&|| Ok(())),
            transfer::MAX_DOWNLOADED,
        )
        .unwrap()
    }

    fn controlled(&self, fake: &Fake, control: &Control<'_>, limit: u64) -> io::Result<Outcome> {
        prepare(
            control,
            self.repo.reader(control),
            Path::new(""),
            self.home.path(),
            Budget::new(limit),
            || Ok(fake),
        )
    }

    fn assert_outcome(&self, result: Outcome, files: &[(&str, &[&str])], classes: &[&str]) {
        assert_eq!(result.populated, !files.is_empty());
        let advisory = (!classes.is_empty())
            .then(|| format!("Go proxy preparation incomplete: {}", classes.join(", ")));
        assert_eq!(result.advisory, advisory);
        self.assert_files(files);
    }

    fn assert_files(&self, files: &[(&str, &[&str])]) {
        let mut expected = BTreeSet::new();
        for (module, extensions) in files {
            for extension in *extensions {
                let path = format!("go-proxy/{}", relative(module, extension));
                if *extension == "info" {
                    let body = fs::read(self.home.path().join(&path)).unwrap();
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                        serde_json::json!({"Version": VERSION})
                    );
                }
                expected.insert(path);
            }
        }
        let root = self.home.path();
        assert_eq!(list(root, root), expected);
        assert_eq!(
            fs::read_dir(root).unwrap().count(),
            usize::from(!files.is_empty())
        );
    }
}

fn list(root: &Path, path: &Path) -> BTreeSet<String> {
    let mut result = BTreeSet::new();
    for entry in fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            result.extend(list(root, &path));
        } else {
            assert!(kind.is_file());
            result.insert(
                path.strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/"),
            );
        }
    }
    result
}

fn relative(module: &str, extension: &str) -> String {
    let escaped = name::escape_pin(module, VERSION).unwrap();
    format!("{}/@v/{}.{extension}", escaped.path, escaped.version)
}

fn url(module: &str, extension: &str) -> String {
    format!("{PROXY}{}", relative(module, extension))
}

fn h1(name: &str, content: &[u8]) -> String {
    let summary = format!("{:x}  {name}\n", Sha256::digest(content));
    format!("h1:{}", STANDARD.encode(Sha256::digest(summary)))
}

fn pin(module: &str, body: &str, full: bool) -> String {
    let mut sum = format!(
        "{module} {VERSION}/go.mod {}\n",
        h1("go.mod", description(module, body).as_bytes())
    );
    if full {
        sum.push_str(&format!(
            "{module} {VERSION} {}\n",
            h1(&zip_name(module), CONTENT)
        ));
    }
    sum
}

fn zip_name(module: &str) -> String {
    format!("{module}@{VERSION}/file.go")
}

fn zip(module: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    writer
        .start_file(zip_name(module), zip::write::SimpleFileOptions::default())
        .unwrap();
    writer.write_all(CONTENT).unwrap();
    writer.finish().unwrap().into_inner()
}

const FULL: &[&str] = &["mod", "info", "zip"];
const META: &[&str] = &["mod", "info"];

#[test]
fn no_selected_project_requirements_or_vendor_does_not_instantiate_transport() {
    let cases: &[&[(&str, &str)]] = &[
        &[("other/go.mod", "not selected")],
        &[("go.mod", "module main\ngo 1.24\n")],
        &[("go.mod", "invalid but unused"), ("vendor/modules.txt", "")],
    ];
    for files in cases {
        let fixture = Fixture::new(files);
        let control = super::super::input_tests::control(&|| Ok(()));
        let result = prepare::<&Fake>(
            &control,
            fixture.repo.reader(&control),
            Path::new(""),
            fixture.home.path(),
            Budget::new(1),
            || panic!("transport must stay idle"),
        )
        .unwrap();
        fixture.assert_outcome(result, &[], &[]);
    }
}

#[test]
fn unsupported_initial_selection_keeps_nothing_and_makes_no_request() {
    let manifest = format!("module main\nreplace {A} => ./a\nreplace {A} => ./b\n");
    let fixture = Fixture::new(&[("go.mod", &manifest)]);
    let fake = Fake::default();
    fixture.assert_outcome(fixture.run(&fake), &[], &["unsupported snapshot inputs"]);
    fake.assert_calls(&[]);
}

#[test]
fn bad_names_and_sums_do_not_block_independent_full_version() {
    let rejected = "git.example/lib";
    let missing = "github.com/org/no-pin";
    let fixture = Fixture::project(
        false,
        &[(A, MOD), (rejected, MOD), (missing, MOD)],
        &[(A, MOD, true), (rejected, MOD, true)],
    );
    let mut fake = Fake::default();
    fake.mod_ok(A, MOD);
    fake.zip_ok(A);
    fixture.assert_outcome(
        fixture.run(&fake),
        &[(A, FULL)],
        &["missing or conflicting checksum", "rejected module name"],
    );
    fake.assert_calls(&[
        "https://proxy.golang.org/github.com/!owner/a/@v/v1.0.0.mod".into(),
        "https://proxy.golang.org/github.com/!owner/a/@v/v1.0.0.zip".into(),
    ]);
}

#[test]
fn modern_build_supplies_legacy_verification_metadata_without_extra_archives() {
    let child = "github.com/org/child";
    let unused = "github.com/org/unused";
    let old = format!("go 1.16\nrequire {B} {VERSION}\n");
    let modern = format!("go 1.24\nrequire {child} {VERSION}\n");
    let fixture = Fixture::project(
        false,
        &[(A, &old)],
        &[
            (A, &old, true),
            (B, &modern, false),
            (child, MOD, true),
            (unused, MOD, true),
        ],
    );
    let mut fake = Fake::default();
    fake.mod_ok(A, &old);
    fake.mod_ok(B, &modern);
    fake.mod_ok(child, MOD);
    fake.zip_ok(A);
    fixture.assert_outcome(
        fixture.run(&fake),
        &[(A, FULL), (B, META), (child, META)],
        &[],
    );
    fake.assert_calls(&[
        url(A, "mod"),
        url(A, "zip"),
        url(B, "mod"),
        url(child, "mod"),
    ]);
}

#[test]
fn legacy_edge_revisits_an_explicit_pin_without_a_second_fetch() {
    let child = "github.com/org/child";
    let old = format!("require {A} {VERSION}\n");
    let modern = format!("go 1.24\nrequire {child} {VERSION}\n");
    for pinned in [true, false] {
        let mut pins = vec![(A, modern.as_str(), true), (B, old.as_str(), true)];
        if pinned {
            pins.push((child, MOD, false));
        }
        let fixture = Fixture::project(false, &[(A, &modern), (B, &old)], &pins);
        let mut fake = Fake::default();
        fake.mod_ok(A, &modern);
        fake.mod_ok(B, &old);
        fake.zip_ok(A);
        fake.zip_ok(B);
        let mut expected = vec![url(A, "mod"), url(B, "mod"), url(A, "zip"), url(B, "zip")];
        let mut files = vec![(A, FULL), (B, FULL)];
        let mut warnings = Vec::new();
        if pinned {
            fake.mod_ok(child, MOD);
            expected.push(url(child, "mod"));
            files.push((child, META));
        } else {
            warnings.push("missing or conflicting checksum");
        }
        fixture.assert_outcome(fixture.run(&fake), &files, &warnings);
        fake.assert_calls(&expected);
    }
}

#[test]
fn bad_artifacts_preserve_verified_metadata_only_in_graph_mode() {
    for graph in [false, true] {
        let fixture = Fixture::project(
            graph,
            &[(A, MOD), (B, MOD)],
            &[(A, MOD, true), (B, MOD, true)],
        );
        let mut fake = Fake::default();
        fake.mod_ok(A, MOD);
        fake.route(url(A, "zip"), |_| Ok(Reply::ok(b"not a zip".to_vec())));
        fake.mod_ok(B, MOD);
        fake.zip_ok(B);
        let expected = if graph {
            vec![(A, META), (B, FULL)]
        } else {
            vec![(B, FULL)]
        };
        fixture.assert_outcome(fixture.run(&fake), &expected, &["invalid module archive"]);
        fake.assert_calls(&[url(A, "mod"), url(B, "mod"), url(A, "zip"), url(B, "zip")]);
    }
}

#[test]
fn not_found_digest_failure_oversize_and_unknown_graph_rows_are_independent() {
    let missing = "github.com/org/missing";
    let wrong = "github.com/org/digest";
    let oversized = "github.com/org/oversized";
    let unknown = "require (\n";
    let fixture = Fixture::project(
        true,
        &[
            (A, MOD),
            (B, unknown),
            (missing, MOD),
            (wrong, MOD),
            (oversized, MOD),
        ],
        &[
            (A, MOD, true),
            (B, unknown, true),
            (missing, MOD, true),
            (wrong, MOD, true),
            (oversized, MOD, true),
        ],
    );
    let mut fake = Fake::default();
    fake.mod_ok(A, MOD);
    fake.zip_ok(A);
    fake.mod_ok(B, unknown);
    fake.route(url(missing, "mod"), |_| {
        Ok(Reply {
            status: StatusCode::NOT_FOUND,
            ..Reply::ok(vec![])
        })
    });
    fake.mod_ok(wrong, "bogus response bytes");
    fake.route(url(oversized, "mod"), |_| {
        Ok(Reply::ok(vec![b'x'; 1024 * 1024 + 1]))
    });
    fixture.assert_outcome(
        fixture.run(&fake),
        &[(A, FULL), (B, META)],
        &[
            "artifact limit",
            "checksum mismatch",
            "unexpected proxy status",
            "unsupported remote manifest",
        ],
    );
    fake.assert_calls(&[
        url(A, "mod"),
        url(A, "zip"),
        url(B, "mod"),
        url(missing, "mod"),
        url(wrong, "mod"),
        url(oversized, "mod"),
    ]);
}

#[test]
fn redirects_only_contact_one_valid_storage_destination_for_zip() {
    let cases = [
        ("zip", SIGNED.to_owned(), true, false),
        (
            "zip",
            SIGNED.replace("proxy-golang-org-prod", "other-bucket"),
            false,
            false,
        ),
        (
            "zip",
            SIGNED.replace("storage.googleapis.com", "other.googleapis.com"),
            false,
            false,
        ),
        (
            "zip",
            SIGNED.replace("storage.googleapis.com", "storage.googleapis.com:444"),
            false,
            false,
        ),
        ("zip", SIGNED.replace("https://", "http://"), false, false),
        (
            "zip",
            SIGNED.replace("https://", "https://identity@"),
            false,
            false,
        ),
        ("zip", format!("{SIGNED}#fragment"), false, false),
        ("zip", SIGNED.replace("/object?", "/?"), false, false),
        ("zip", format!("{SIGNED}&Signature=second"), false, false),
        (
            "zip",
            SIGNED.replace("Expires=10", "Expires=ten"),
            false,
            false,
        ),
        (
            "zip",
            SIGNED.replace("Signature=secret%2Bquery", "Signature="),
            false,
            false,
        ),
        ("zip", SIGNED.to_owned(), true, true),
        ("mod", SIGNED.to_owned(), false, false),
    ];
    for (extension, location, follow, second) in cases {
        let fixture = Fixture::ordinary(&[(A, MOD)]);
        let mut fake = Fake::default();
        let mut expected = vec![url(A, "mod")];
        if extension == "zip" {
            expected.push(url(A, "zip"));
            fake.mod_ok(A, MOD);
        }
        if follow {
            expected.push(location.clone());
            fake.route(location.clone(), move |_| {
                Ok(if second {
                    Reply::redirect(SIGNED.replace("object?", "second?"))
                } else {
                    Reply::ok(zip(A))
                })
            });
        }
        fake.route(url(A, extension), move |_| Ok(Reply::redirect(&location)));
        let outcome = fixture.run(&fake);
        if let Some(advisory) = &outcome.advisory {
            assert!(!advisory.contains("secret"));
            assert!(!advisory.contains("GoogleAccessId"));
        }
        if follow && !second {
            fixture.assert_outcome(outcome, &[(A, FULL)], &[]);
        } else {
            fixture.assert_outcome(outcome, &[], &["rejected proxy redirect"]);
        }
        fake.assert_calls(&expected);
    }
}

#[test]
fn graph_replay_rereads_private_metadata_and_zips_wait_for_the_new_leaf() {
    let pruned = "github.com/org/pruned";
    let bridge = "github.com/org/bridge";
    let legacy = "github.com/org/legacy";
    let leaf = "github.com/org/leaf";
    let a_mod = format!("go 1.24\nrequire {pruned} {VERSION}\n");
    let b_mod = format!("go 1.16\nrequire {bridge} {VERSION}\n");
    let pruned_mod = format!("go 1.24\nrequire {leaf} {VERSION}\n");
    let bridge_mod = format!("require {legacy} {VERSION}\n");
    let legacy_mod = format!("require {pruned} {VERSION}\n");
    for corrupt in [false, true] {
        let roots = [(A, a_mod.as_str()), (B, b_mod.as_str())];
        let fixture = Fixture::project(
            true,
            &roots,
            &[
                (A, &a_mod, true),
                (B, &b_mod, true),
                (pruned, &pruned_mod, true),
                (bridge, &bridge_mod, true),
                (legacy, &legacy_mod, true),
                (leaf, MOD, true),
            ],
        );
        let mut fake = Fake::default();
        for (module, body) in [
            (A, a_mod.as_str()),
            (B, &b_mod),
            (pruned, &pruned_mod),
            (bridge, &bridge_mod),
            (leaf, MOD),
        ] {
            fake.mod_ok(module, body);
        }
        let root = fixture.home.path().to_path_buf();
        let meta = root.join(".go-proxy-staging").join(relative(pruned, "mod"));
        let original = description(pruned, &pruned_mod);
        let body = description(legacy, &legacy_mod);
        fake.route(url(legacy, "mod"), move |_| {
            assert_eq!(fs::read_to_string(&meta).unwrap(), original);
            if corrupt {
                // Violate the staging invariant from the fixture, not from a
                // job. The read-back must catch the change instead of using a
                // copy in memory or refetching from the proxy.
                fs::write(&meta, "mutated staged metadata").unwrap();
            }
            Ok(Reply::ok(body.as_bytes().to_vec()))
        });
        let mut expected = [A, B, pruned, bridge, legacy]
            .map(|module| url(module, "mod"))
            .to_vec();
        for module in [A, B, pruned, bridge, legacy, leaf] {
            let root = root.clone();
            fake.route(url(module, "zip"), move |_| {
                assert!(root
                    .join(".go-proxy-staging")
                    .join(relative(leaf, "mod"))
                    .is_file());
                assert!(!root.join("go-proxy").exists());
                Ok(Reply::ok(zip(module)))
            });
        }
        if corrupt {
            let control = super::super::input_tests::control(&|| Ok(()));
            let error = fixture
                .controlled(&fake, &control, transfer::MAX_DOWNLOADED)
                .err()
                .unwrap();
            assert_eq!(error.to_string(), "unsafe Go proxy staging");
            fixture.assert_files(&[]);
        } else {
            expected.push(url(leaf, "mod"));
            expected.extend([A, B, pruned, bridge, legacy, leaf].map(|module| url(module, "zip")));
            let files = [A, B, pruned, bridge, legacy, leaf].map(|module| (module, FULL));
            fixture.assert_outcome(fixture.run(&fake), &files, &[]);
        }
        fake.assert_calls(&expected);
    }
}

#[test]
fn exceeding_download_bytes_retains_already_verified_graph_metadata() {
    let a_mod = format!("go 1.24\nrequire {B} {VERSION}\n");
    let fixture = Fixture::project(true, &[(A, &a_mod)], &[(A, &a_mod, true), (B, MOD, true)]);
    let mut fake = Fake::default();
    fake.mod_ok(A, &a_mod);
    fake.mod_ok(B, MOD);
    let control = super::super::input_tests::control(&|| Ok(()));
    let result = fixture
        .controlled(
            &fake,
            &control,
            (description(A, &a_mod).len() + description(B, MOD).len() - 1) as u64,
        )
        .unwrap();
    fixture.assert_outcome(result, &[(A, META)], &["download byte limit"]);
    fake.assert_calls(&[url(A, "mod"), url(B, "mod")]);
}

#[test]
fn preexisting_proxy_is_refused_without_touching_it() {
    let fixture = Fixture::ordinary(&[(A, MOD)]);
    let proxy = fixture.home.path().join("go-proxy");
    fs::create_dir(&proxy).unwrap();
    fs::write(proxy.join("sentinel"), b"leave alone").unwrap();
    let fake = Fake::default();
    let control = super::super::input_tests::control(&|| Ok(()));
    let error = fixture
        .controlled(&fake, &control, transfer::MAX_DOWNLOADED)
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "unsafe Go proxy staging");
    assert_eq!(fs::read(proxy.join("sentinel")).unwrap(), b"leave alone");
    assert_eq!(fs::read_dir(fixture.home.path()).unwrap().count(), 1);
    fake.assert_calls(&[]);
}
