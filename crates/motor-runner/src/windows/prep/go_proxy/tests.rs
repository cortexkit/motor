use super::*;
use cortexkit_test_support::ScratchDir;
use std::{sync::Arc, time::Duration};

const DEPENDENCY: &str = "https://example.invalid/rust-dep.git";
const MODULE: &str = "module go.example/fixture\n\ngo 1.24\n";

struct Fixture {
    scratch: ScratchDir,
    source: PathBuf,
    shared_cargo: PathBuf,
    trees: Arc<Trees>,
    config: Config,
    request: motor_protocol::Run,
}

impl Fixture {
    fn new() -> Self {
        let scratch = ScratchDir::new("windows-go-preparation");
        let source = scratch.join("source");
        fs::create_dir_all(source.join("project")).unwrap();
        git(&source, &["init", "-q"]);
        fs::write(source.join("project/go.mod"), MODULE).unwrap();
        fs::write(
            source.join("project/main.go"),
            "package main\nfunc main() {}\n",
        )
        .unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-qm", "snapshot"]);
        let commit = git(&source, &["rev-parse", "HEAD"]);
        let mut config = Config::new(scratch.join("state"), "windows-go");
        config.windows = Some(Arc::new(crate::windows::VmConfig {
            layout_root: scratch.join("windows"),
            baseline: "baseline.vhdx".into(),
            overlay_growth_quota_bytes: 40 << 30,
            memory_mib: 16384,
            vm_processors: None,
            cpu_set: vec![0, 1, 2, 3],
            toolchain_version: "test".into(),
            concurrent_jobs: 1,
            hold_window: None,
            bun: Default::default(),
        }));
        let trees = Arc::new(Trees {
            mirrors: config.state_dir().join("mirrors"),
            state: config.state_dir(),
            mirror_locks: Default::default(),
            compacting: Default::default(),
        });
        let dependency = trees.dependency_mirror(DEPENDENCY);
        for path in [trees.mirror("/repo"), dependency.clone()] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            git(
                &source,
                &["clone", "--bare", "-q", ".", path.to_str().unwrap()],
            );
        }
        git(
            &dependency,
            &[
                "update-ref",
                &format!("refs/ck-motor/dep/{commit}"),
                &commit,
            ],
        );
        let hook_trees = trees.clone();
        config.windows_prepare = Some(Arc::new(move |path| {
            let plan: Plan = read_json(path)?;
            assert_eq!(plan.routes[DEPENDENCY], dependency);
            // This stage must hold the real dependency-route lock. The Go step
            // is allowed to stall only after this guard has been released.
            let lock = hook_trees.dependency_lock(&dependency);
            assert!(matches!(
                lock.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            execute_with_registry(path, |_, _, _, _| panic!("no Cargo manifests"))
        }));
        let shared_cargo = scratch.join("shared-cargo");
        fs::create_dir(&shared_cargo).unwrap();
        fs::write(shared_cargo.join("sentinel"), b"shared").unwrap();
        config.fixture_cargo_home = Some(shared_cargo.clone());
        let request = serde_json::from_value(serde_json::json!({
            "job_id": Uuid::now_v7(),
            "workspace_key": "/checkout",
            "repository_root": "/repo",
            "cwd": "/checkout/project",
            "command": "go build ./...",
            "env": {},
            "queue_wait_limit_s": 300,
            "snapshot_commit": commit,
            "tree_hash": git(&source, &["rev-parse", "HEAD^{tree}"]),
            "integration_tip": commit,
            "siblings": [],
            "bundles": [],
            "git_dependencies": [{"url": DEPENDENCY, "commits": [commit]}],
        }))
        .unwrap();
        Self {
            scratch,
            source,
            shared_cargo,
            trees,
            config,
            request,
        }
    }

    fn job(&self) -> (Setup, PathBuf) {
        let id = Uuid::now_v7();
        let mut request = self.request.clone();
        request.job_id = id;
        let staging = self.scratch.join(id.to_string());
        fs::create_dir(&staging).unwrap();
        (
            Setup {
                id,
                request,
                cache_write_account: None,
                cpus: Vec::new(),
                memory_mib: None,
                recorded: BTreeMap::new(),
                snapshots: None,
                #[cfg(target_os = "linux")]
                previous_snapshot: None,
            },
            staging,
        )
    }

    fn unpack(&self, tar: &Path) -> PathBuf {
        let guest = self.scratch.join(format!("guest-{}", Uuid::now_v7()));
        fs::create_dir(&guest).unwrap();
        motor_winagent::unpack_tree(
            &mut File::open(tar).unwrap(),
            &guest.join("sources"),
            &guest.join("cargo-home"),
        )
        .unwrap();
        guest
    }
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn populated() -> go_modules::Outcome {
    go_modules::Outcome {
        populated: true,
        advisory: None,
    }
}

#[test]
fn stages_the_file_proxy_without_changing_sources_or_shared_cargo() {
    let f = Fixture::new();
    let (setup, staging) = f.job();
    let relative_proxy = Path::new("go-proxy/github.com/!owner/pkg/@v");
    let files: [(&str, &[u8]); 3] = [
        ("v2.0.0+incompatible.mod", b"module github.com/Owner/pkg\n"),
        (
            "v2.0.0+incompatible.info",
            br#"{"Version":"v2.0.0+incompatible"}"#,
        ),
        ("v2.0.0+incompatible.zip", b"opaque archive payload"),
    ];
    let prepared = prepare_with_go(
        &f.config,
        &f.trees,
        &setup,
        &staging,
        |_, objects, tree, cwd, home| {
            assert_eq!(objects.as_path(), f.trees.mirror("/repo"));
            assert_eq!(tree, setup.request.tree_hash);
            assert_eq!(cwd, Path::new("project"));
            assert_eq!(home.as_path(), staging.join("cargo-home"));
            let staged = staging.join("m/checkout/project/go.mod");
            assert_eq!(fs::read_to_string(staged)?, MODULE);
            let proxy = home.as_path().join(relative_proxy);
            fs::create_dir_all(&proxy)?;
            for (name, bytes) in files {
                fs::write(proxy.join(name), bytes)?;
            }
            Ok(populated())
        },
    )
    .unwrap();
    assert!(prepared.warnings.is_empty());
    let guest = f.unpack(&prepared.path);
    let proxy = guest.join("cargo-home").join(relative_proxy);
    for (name, bytes) in files {
        assert_eq!(fs::read(proxy.join(name)).unwrap(), bytes);
    }
    assert_eq!(
        fs::read_to_string(guest.join("sources/checkout/project/go.mod")).unwrap(),
        MODULE
    );
    assert_eq!(
        motor_winagent::inventory(&guest.join("sources"))
            .unwrap()
            .len(),
        2
    );
    assert!(git(&f.source, &["status", "--porcelain"]).is_empty());
    assert_eq!(
        fs::read(f.shared_cargo.join("sentinel")).unwrap(),
        b"shared"
    );
    assert_eq!(fs::read_dir(&f.shared_cargo).unwrap().count(), 1);

    // A fresh job that does not publish Go dependencies transports neither the
    // earlier proxy nor a placeholder; the guest will select GOPROXY=off.
    let (next, fresh_staging) = f.job();
    let next = prepare(&f.config, &f.trees, &next, &fresh_staging).unwrap();
    assert!(next.warnings.is_empty(), "{}", next.warnings);
    let fresh_guest = f.unpack(&next.path);
    assert!(!fresh_guest.join("cargo-home/go-proxy").exists());
}

#[test]
fn another_job_takes_the_same_route_while_go_download_is_stalled() {
    let f = Fixture::new();
    let (first, first_staging) = f.job();
    let (second, second_staging) = f.job();
    let (entered, go_started) = std::sync::mpsc::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    let guard = Duration::from_secs(10);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            prepare_with_go(
                &f.config,
                &f.trees,
                &first,
                &first_staging,
                move |_, _, _, _, _| {
                    entered.send(()).unwrap();
                    wait.recv_timeout(guard)
                        .expect("second job blocked on route while Go waited");
                    Ok(go_modules::Outcome {
                        populated: false,
                        advisory: None,
                    })
                },
            )
            .unwrap();
        });
        go_started.recv_timeout(guard).unwrap();
        // The configured source staging hook checks that the second job has
        // acquired the same dependency-route guard as the first job did.
        prepare(&f.config, &f.trees, &second, &second_staging).unwrap();
        resume.send(()).unwrap();
        first.join().unwrap();
    });
}

#[test]
fn drops_untransportable_go_proxy_with_one_advisory_but_rejects_bad_base() {
    let f = Fixture::new();
    for names in [["CON.mod", "valid.mod"], ["Pkg", "pkg"]] {
        let (setup, staging) = f.job();
        let prepared =
            prepare_with_go(&f.config, &f.trees, &setup, &staging, |_, _, _, _, home| {
                let proxy = home.as_path().join(DIR);
                fs::create_dir(&proxy)?;
                for name in names {
                    fs::write(proxy.join(name), b"not transported")?;
                }
                Ok(go_modules::Outcome {
                    populated: true,
                    advisory: Some("Go proxy preparation incomplete: checksum mismatch".into()),
                })
            })
            .unwrap();
        assert!(!staging.join("cargo-home/go-proxy").exists());
        let guest = f.unpack(&prepared.path);
        assert!(!guest.join("cargo-home/go-proxy").exists());
        assert_eq!(prepared.warnings, "Go proxy preparation incomplete: checksum mismatch, unsupported Windows transport path\n");
    }

    let (setup, staging) = f.job();
    let result = prepare_with_go(&f.config, &f.trees, &setup, &staging, |_, _, _, _, home| {
        let proxy = home.as_path().join(DIR);
        fs::create_dir(&proxy)?;
        fs::write(proxy.join("CON.mod"), b"not transported")?;
        fs::write(staging.join("m/checkout/CON.txt"), b"bad base entry")?;
        Ok(populated())
    });
    assert!(result
        .err()
        .unwrap()
        .to_string()
        .contains("reserved Windows device path"));
    assert!(!staging.join("tree.tar").exists());
}

#[test]
fn cancelled_go_preparation_does_not_transfer_a_proxy() {
    let f = Fixture::new();
    let (setup, staging) = f.job();
    let setup_control = Arc::new(setup_control::SetupControl::new());
    let result = setup_control::scope(setup_control.clone(), || {
        prepare_with_go(
            &f.config,
            &f.trees,
            &setup,
            &staging,
            |control, objects, tree, cwd, home| {
                setup_control.stop(setup_control::StopReason::JobEnded);
                // A download thread does not inherit the setup thread's scope.
                std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            assert!(matches!(
                                control.check(),
                                Err(go_modules::InputError::Stopped(_))
                            ));
                        })
                        .join()
                        .unwrap();
                });
                go_modules::prepare(control, objects, tree, cwd, home)
            },
        )
    });
    assert!(setup_control::is_stopped(&result.err().unwrap()));
    assert!(!staging.join("cargo-home/go-proxy").exists());
    assert!(!staging.join("tree.tar").exists());
}

#[cfg(unix)]
#[test]
fn refuses_to_remove_a_redirected_proxy() {
    let f = Fixture::new();
    let (setup, staging) = f.job();
    let result = prepare_with_go(&f.config, &f.trees, &setup, &staging, |_, _, _, _, home| {
        std::os::unix::fs::symlink(&f.shared_cargo, home.as_path().join(DIR))?;
        Ok(populated())
    });
    assert_eq!(result.err().unwrap().to_string(), "unsafe Go proxy staging");
    assert!(!staging.join("tree.tar").exists());
    assert_eq!(
        fs::read(f.shared_cargo.join("sentinel")).unwrap(),
        b"shared"
    );
}
