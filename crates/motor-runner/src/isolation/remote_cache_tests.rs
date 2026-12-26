//! The remote cache transport in job units: which sockets each unit
//! gets, how its fixed shell starts the forwarders, and what a unit can do to
//! its own forwarder.
//!
//! Most tests here run without sudo or the job accounts. They build units
//! with the real preparation code (privileged commands answered by
//! [`fake_privileged_output`]) or take the shell a unit command renders, and
//! run that shell directly on this host against a real gateway, with
//! `/motor-output`, the forwarder and the socket directory pointed at their
//! host paths. On this host every unit shares one network namespace, so each
//! unit gets its own forwarder port; in a real unit each has a private
//! loopback. The tests marked as needing the isolation gate run real units.
use super::*;
use crate::remote_cache::gateway::{Endpoint, Tool};
use crate::remote_cache::transport::tests::{
    free_port, s3_path, stored_sccache, FakeCache, ProcessGroup,
};
use crate::remote_cache::transport::{Forwarder, Transport};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

/// A unit shell running on this host, in its own process group.
struct Running {
    child: std::process::Child,
    _group: ProcessGroup,
}

impl Running {
    /// Waits for the shell; returns its exit code and standard output. The
    /// process group, and any forwarder still serving in it, is killed when
    /// `self` is dropped.
    fn finish(mut self) -> (Option<i32>, String) {
        let mut stdout = String::new();
        self.child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        (self.child.wait().unwrap().code(), stdout)
    }
}

/// Starts the shell `sandbox` renders for `command` (without the durable
/// gate's files) on this host. `forwarder` is the forwarder binary to run and
/// `sockets` the unit's socket directory, which becomes the shell's working
/// directory so the forwarder can name its socket by a short relative path.
fn start_unit_shell(
    sandbox: &Sandbox,
    command: &str,
    forwarder: &Path,
    sockets: &Path,
    workspace: &Path,
) -> Running {
    use std::os::unix::process::CommandExt;
    let rendered = sandbox
        .command(command, workspace, &[], false, &[], 0)
        .unwrap();
    let args: Vec<_> = rendered
        .get_args()
        .map(|arg| arg.to_str().unwrap().to_owned())
        .collect();
    assert_eq!(args.last().unwrap(), command);
    let shell = args[args.len() - 3]
        .replace("/motor-tools/cache-forwarder", forwarder.to_str().unwrap())
        .replace("/motor-gateway/", "");
    let mut child = Command::new("/bin/bash")
        .args(["-c", &shell, USER, command])
        .current_dir(sockets)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let group = ProcessGroup(child.id() as i32);
    // Release the gate.
    child.stdin.take().unwrap().write_all(b"x").unwrap();
    Running {
        child,
        _group: group,
    }
}

/// Shell source that sends one request through the forwarder on `port` and
/// prints the whole answer.
fn request(port: u16, method: &str, path: &str, body: &str) -> String {
    let length = if method == "PUT" {
        format!("content-length: {}\\r\\n", body.len())
    } else {
        String::new()
    };
    format!(
        "exec 3<>/dev/tcp/127.0.0.1/{port} || exit 41; printf '{method} {path} HTTP/1.1\\r\\nhost: x\\r\\nconnection: close\\r\\n{length}\\r\\n{body}' >&3; cat <&3; exec 3>&-; echo; "
    )
}

/// Shell source that kills every forwarder in the unit's own process group
/// and prints `killed` for each.
const KILL_OWN_FORWARDER: &str = "read -r _ _ _ _ group _ </proc/self/stat; for p in /proc/[0-9]*; do read -r _ _ _ _ g _ <\"$p/stat\" 2>/dev/null || continue; test \"$g\" = \"$group\" || continue; read -r c <\"$p/comm\" 2>/dev/null || continue; if test \"$c\" = cache-forwarder; then kill -9 \"${p##*/}\" && echo killed; fi; done; ";

/// Shell source that prints how many forwarders run in the unit's own
/// process group.
const COUNT_OWN_FORWARDERS: &str = "read -r _ _ _ _ group _ </proc/self/stat; n=0; for p in /proc/[0-9]*; do read -r _ _ _ _ g _ <\"$p/stat\" 2>/dev/null || continue; test \"$g\" = \"$group\" || continue; read -r c <\"$p/comm\" 2>/dev/null || continue; if test \"$c\" = cache-forwarder; then n=$((n+1)); fi; done; echo forwarders=$n; ";

fn with_forwarders(mut sandbox: Sandbox, forwarders: &[Forwarder]) -> Sandbox {
    sandbox.cache_forwarders = forwarders.to_vec();
    sandbox
}

fn rendered_argv(
    sandbox: &Sandbox,
    f: &Fixture,
    durable: bool,
    env: &[(String, String)],
) -> String {
    let command = sandbox
        .command("cargo test", &f.workspace, env, durable, &[1, 2], 2)
        .unwrap();
    let scratch = f.scratch.to_str().unwrap();
    let id = sandbox.id.to_string();
    let mut text = format!("{}\n", command.get_program().to_str().unwrap());
    for arg in command.get_args() {
        let arg = arg
            .to_str()
            .unwrap()
            .replace(scratch, "<SCRATCH>")
            .replace(&id, "<ID>");
        text.push_str(&arg);
        text.push('\n');
    }
    text
}

/// SHA-256 of the rendered argv of every remote case below.
const REMOTE_PINNED_SHA256: &str =
    "6ff1782093d5a801671a0327f760faf3c117a9793748ca480c2eb898e330a056";

/// Every unit kind, rendered with and without forwarders: only forwarder starts
/// and active-tool statistics change. Forwarders start right after the gate; with no
/// forwarders nothing changes at all (the argv pinned in `command_golden`
/// covers the unchanged units byte for byte).
#[test]
fn forwarders_start_right_after_the_gate_and_change_nothing_else() {
    let f = Fixture::new();
    let bound = |mut sandbox: Sandbox| {
        sandbox.read_only = vec!["/usr".into(), "/etc/passwd".into()];
        sandbox.read_write = vec![f.workspace.to_str().unwrap().into()];
        sandbox
    };
    let job_tools = [Forwarder::new(Tool::Sccache, 4301)];
    let make = |kind: &str| {
        let sandbox = bound(f.command_sandbox());
        match kind {
            "tenant" => sandbox.in_tenant_vm(true),
            "boat-private-pids" => sandbox.with_boat_profile(true, true, Some(14 << 30)),
            _ => sandbox,
        }
    };
    let cases: [(&str, &[Forwarder]); 3] = [
        ("build-server", &job_tools),
        ("tenant", &job_tools),
        ("boat-private-pids", &job_tools),
    ];
    let cached = [("SCCACHE_DIR".to_string(), "/motor-cache".to_string())];
    let mut pinned = String::new();
    for (name, tools) in cases {
        let starts: String = tools.iter().map(Forwarder::start).collect();
        assert_eq!(
            starts,
            tools
                .iter()
                .map(|forwarder| format!(
                    "/motor-tools/cache-forwarder 127.0.0.1:{} /motor-gateway/{}.sock </dev/null >/dev/null 2>&1; ",
                    forwarder.port(),
                    forwarder.tool().id()
                ))
                .collect::<String>()
        );
        let remote = with_forwarders(make(name), tools);
        let mut plain = make(name);
        plain.id = remote.id;
        // sccache statistics are captured once its integration is on, which
        // also covers a unit without a local cache directory.
        for durable in [true, false] {
            for env in [&[][..], &cached[..]] {
                let with = rendered_argv(&remote, &f, durable, env);
                let without = rendered_argv(&plain, &f, durable, env);
                assert!(
                    with.contains(&format!("\n{SHELL_GATE}{starts}")),
                    "{name}: {with}"
                );
                assert_eq!(with.matches(&starts).count(), 1, "{name}: {with}");
                let stripped = with.replacen(&starts, "", 1);
                let stats_command = " sccache --show-stats --stats-format=json >/motor-output/cache-stats 2>/dev/null || true;";
                let expected = if durable && env.is_empty() {
                    assert_eq!(stripped.matches(stats_command).count(), 1, "{name}: {with}");
                    stripped.replacen(stats_command, "", 1)
                } else {
                    stripped
                };
                assert_eq!(expected, without, "{name}");
                pinned.push_str(&format!(
                    "== {name} durable={durable} cached={}\n",
                    !env.is_empty()
                ));
                pinned.push_str(&with);
            }
        }
    }
    let digest = format!("{:x}", sha2::Sha256::digest(pinned.as_bytes()));
    assert!(
        digest == REMOTE_PINNED_SHA256,
        "remote unit argv changed (sha256 {digest}); if intended, update REMOTE_PINNED_SHA256. Rendered argv:\n{pinned}"
    );
}

/// A Cargo workspace committed to Git, as sandbox preparation expects.
fn cargo_fixture(workspace: &Path) -> String {
    fs::create_dir_all(workspace.join("src")).unwrap();
    fs::write(workspace.join("src/lib.rs"), "pub fn fixture() {}\n").unwrap();
    fs::write(
        workspace.join("Cargo.toml"),
        "[package]\nname = 'transport-fixture'\nversion = '0.1.0'\nedition = '2021'\n",
    )
    .unwrap();
    fs::write(
        workspace.join("Cargo.lock"),
        "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 3\n\n[[package]]\nname = \"transport-fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    workspace::git(workspace, &["init", "-q"]).unwrap();
    workspace::git(workspace, &["add", "."]).unwrap();
    workspace::git(workspace, &["write-tree"]).unwrap()
}

/// A job unit as a Boat or tenant VM prepares it (no shared compile cache,
/// no compiler supervisor), with or without a remote cache.
fn prepare_job(f: &Fixture, tree: &str, remote: Option<&Transport>) -> Sandbox {
    prepare_job_with_shared_cache(f, tree, false, remote)
}

fn prepare_job_with_shared_cache(
    f: &Fixture,
    tree: &str,
    shared_compile_cache: bool,
    remote: Option<&Transport>,
) -> Sandbox {
    prepare_job_in(f, &f.workspace, tree, shared_compile_cache, remote)
}

fn prepare_job_in(
    f: &Fixture,
    workspace: &Path,
    tree: &str,
    shared_compile_cache: bool,
    remote: Option<&Transport>,
) -> Sandbox {
    let target = workspace.with_extension("job-target");
    fs::create_dir_all(&target).unwrap();
    Sandbox::prepare_with_dependencies(
        Uuid::now_v7(),
        &f.state,
        workspace,
        &target,
        &[],
        None,
        &f.state.join("slots"),
        1,
        &BTreeMap::new(),
        &BTreeMap::new(),
        tree,
        workspace.to_str().unwrap(),
        false,
        shared_compile_cache,
        None,
        &JavascriptTools::for_role(ToolchainRole::BuildServer),
        remote,
        false,
        None,
        &[],
    )
    .unwrap_or_else(|error| panic!("prepare job sandbox: {error}"))
}

/// A job of another workspace, prepared next to the job under test.
fn prepare_other_job(f: &Fixture, remote: &Transport) -> Sandbox {
    let workspace = f.scratch.join("other-workspace");
    fs::create_dir_all(&workspace).unwrap();
    let tree = cargo_fixture(&workspace);
    prepare_job_in(f, &workspace, &tree, false, Some(remote))
}

/// A unit's mounts with its private runtime directory replaced by a
/// placeholder, so units prepared under different ids compare.
fn mounts(sandbox: &Sandbox) -> (Vec<String>, Vec<String>) {
    let runtime = word(&sandbox.runtime.0).unwrap();
    let neutral = |list: &Vec<String>| {
        list.iter()
            .map(|mount| mount.replace(&runtime, "<RUNTIME>"))
            .collect()
    };
    (neutral(&sandbox.read_only), neutral(&sandbox.read_write))
}

/// Whether the command line names `path` or anything under it.
fn names(arguments: &[String], path: &Path) -> bool {
    let path = path.to_str().unwrap();
    arguments.iter().any(|argument| argument.starts_with(path))
}

#[test]
fn ccache_outputs_are_preallocated_bound_and_granted() {
    let f = Fixture::new();
    fs::write(
        f.workspace.join("unit.c"),
        "int answer(void) { return 42; }",
    )
    .unwrap();
    workspace::git(&f.workspace, &["init", "-q"]).unwrap();
    workspace::git(&f.workspace, &["add", "."]).unwrap();
    let tree = workspace::git(&f.workspace, &["write-tree"]).unwrap();
    let cache = FakeCache::new();
    let remote = cache.transport(&[(Tool::Ccache, free_port())]);
    let acls = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let log = acls.clone();
    crate::systemd::with_process_hook(
        Box::new(move |command| {
            let args = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            log.lock().unwrap().push(args);
            fake_privileged_output(command).unwrap_or_else(|| command.output())
        }),
        || {
            let target = f.scratch.join("ccache-job-target");
            fs::create_dir_all(&target).unwrap();
            let sandbox = Sandbox::prepare_with_dependencies(
                Uuid::now_v7(),
                &f.state,
                &f.workspace,
                &target,
                &[],
                None,
                &f.state.join("slots"),
                1,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &tree,
                f.workspace.to_str().unwrap(),
                false,
                false,
                None,
                &JavascriptTools::for_role(ToolchainRole::BuildServer),
                Some(&remote),
                false,
                None,
                &[],
            )
            .unwrap();
            let stats = sandbox.runtime.0.join("output/ccache-stats");
            assert!(fs::symlink_metadata(&stats).unwrap().is_file());
            assert_eq!(fs::metadata(&stats).unwrap().len(), 0);
            assert!(sandbox
                .read_write
                .contains(&bind(&stats, Path::new("/motor-output/ccache-stats")).unwrap()));
            assert!(acls
                .lock()
                .unwrap()
                .iter()
                .any(|args| args.iter().any(|arg| arg == stats.to_str().unwrap())));
            let command = sandbox
                .command("exit 7", &f.workspace, &[], true, &[], 0)
                .unwrap();
            let args = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let shell = &args[args.len() - 3];
            assert!(shell.contains("ccache --print-stats >/motor-output/ccache-stats"));
            assert!(shell.find("code=$?").unwrap() < shell.find("ccache --print-stats").unwrap());
        },
    );
    assert!(!output_names(false).contains(&"ccache-stats"));
}

#[test]
fn ccache_stats_capture_preserves_the_build_exit_code_even_if_stats_fail() {
    let f = Fixture::new();
    let output = f.scratch.join("capture-output");
    fs::create_dir_all(&output).unwrap();
    fs::write(output.join("ccache-stats"), "").unwrap();
    fs::write(output.join("exit"), [b' '; 32]).unwrap();
    let shell = with_ccache_statistics(
        "code=7; printf '%s\\n' \"$code\" 1<>/motor-output/exit; exit \"$code\"",
        true,
    )
    .replace("/motor-output", output.to_str().unwrap());
    let stub = "ccache() { printf 'remote_storage_hit 1\\nremote_storage_error 0\\nremote_storage_timeout 0\\n'; return 9; }; ";
    let status = Command::new("/bin/bash")
        .args(["-c", &format!("{stub}{shell}")])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(7));
    let stats =
        crate::remote_cache::ccache::statistics(&fs::read(output.join("ccache-stats")).unwrap())
            .unwrap();
    assert_eq!(stats[crate::remote_cache::ccache::REMOTE_HIT], 1);
    assert!(fs::read_to_string(output.join("exit"))
        .unwrap()
        .starts_with("7\n"));
}

fn assert_hosted_remote_sccache(role: crate::remote_cache::provisioning::HostRole) {
    use crate::remote_cache::provisioning::HostRole;

    let f = Fixture::new();
    let tree = cargo_fixture(&f.workspace);
    let mut config = crate::engine::Config::new(&f.state, "hosted-cache");
    config.isolate_jobs = true;
    config.remote_cache = true;
    config.boat_profile = role == HostRole::Boat;
    config.tenant_vm = role == HostRole::TenantVm;
    assert!(!config.shared_compile_cache());
    assert!(config.remote_cache_available().is_some());
    let cache = FakeCache::new();
    let port = free_port();
    let remote = cache.transport(&[(Tool::Sccache, port)]);
    crate::systemd::with_process_hook(
        Box::new(|command| fake_privileged_output(command).unwrap_or_else(|| command.output())),
        || {
            let job = prepare_job_with_shared_cache(
                &f,
                &tree,
                config.shared_compile_cache(),
                Some(&remote),
            )
            .in_tenant_vm(config.tenant_vm)
            .with_boat_profile(config.boat_profile, true, None);
            let tools = job.runtime.0.join("tools");
            assert!(job
                .read_only
                .contains(&bind(&tools, Path::new("/motor-tools")).unwrap()));
            assert_eq!(
                fs::read_to_string(tools.join("sccache")).unwrap(),
                include_str!("../sccache-wrapper.sh")
            );
            for executable in ["sccache", "sccache.ready", "cache-forwarder"] {
                assert_eq!(
                    fs::metadata(tools.join(executable))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o755,
                    "{executable}"
                );
            }
            let cargo = PathBuf::from(host_inputs::environment("CARGO_HOME").unwrap());
            assert_eq!(
                fs::read_to_string(tools.join("sccache.backend")).unwrap(),
                cargo.join("bin/sccache").to_str().unwrap()
            );
            assert!(job.path.starts_with("/motor-tools:"));
            assert_eq!(job.cache_forwarders, [Forwarder::new(Tool::Sccache, port)]);
            assert_eq!(
                job.runtime.2.get().unwrap().listeners()[0]
                    .binding()
                    .endpoint(),
                Endpoint::Read
            );

            let env = crate::remote_cache::environment::delta(
                role,
                &job.cache_forwarders,
                "fleet-bucket",
                "gra",
            );
            assert_eq!(env["RUSTC_WRAPPER"], "/motor-tools/sccache");
            assert_eq!(env["SCCACHE_ENDPOINT"], format!("http://127.0.0.1:{port}"));
            assert_eq!(env["SCCACHE_S3_RW_MODE"], "READ_ONLY");
            for local in [
                "SCCACHE_DIR",
                "SCCACHE_LOCAL_RW_MODE",
                "SCCACHE_MULTILEVEL_CHAIN",
            ] {
                assert!(!env.contains_key(local), "{local}: {env:?}");
            }
            assert!(!job
                .read_only
                .iter()
                .chain(&job.read_write)
                .any(|mount| mount.contains("/motor-cache")));
            assert!(!f.state.join("sccache").exists());
        },
    );
}

#[test]
fn boat_remote_cache_installs_sccache_without_a_local_level() {
    assert_hosted_remote_sccache(crate::remote_cache::provisioning::HostRole::Boat);
}

#[test]
fn tenant_remote_cache_installs_sccache_without_a_local_level() {
    assert_hosted_remote_sccache(crate::remote_cache::provisioning::HostRole::TenantVm);
}

#[test]
fn build_server_sccache_files_path_and_local_mount_are_unchanged_by_remote_cache() {
    let f = Fixture::new();
    let tree = cargo_fixture(&f.workspace);
    let config = crate::engine::Config::new(&f.state, "build-server-cache");
    assert!(config.shared_compile_cache());
    let cache = FakeCache::new();
    let remote = cache.transport(&[(Tool::Sccache, free_port())]);
    crate::systemd::with_process_hook(
        Box::new(|command| fake_privileged_output(command).unwrap_or_else(|| command.output())),
        || {
            let prepare = |remote| {
                prepare_job_with_shared_cache(&f, &tree, config.shared_compile_cache(), remote)
            };
            let plain = prepare(None);
            let job = prepare(Some(&remote));
            for name in ["sccache", "sccache.ready", "sccache.backend"] {
                let installed = job.runtime.0.join("tools").join(name);
                let baseline = plain.runtime.0.join("tools").join(name);
                assert_eq!(fs::read(&installed).unwrap(), fs::read(&baseline).unwrap());
                assert_eq!(
                    fs::metadata(installed).unwrap().permissions().mode(),
                    fs::metadata(baseline).unwrap().permissions().mode()
                );
            }
            assert_eq!(job.path, plain.path);
            let (mut read_only, read_write) = mounts(&job);
            let gateway = bind(&job.runtime.0.join("gateway"), Path::new("/motor-gateway"))
                .unwrap()
                .replace(&word(&job.runtime.0).unwrap(), "<RUNTIME>");
            assert!(read_only.contains(&gateway));
            read_only.retain(|mount| *mount != gateway);
            assert!(read_only
                .iter()
                .any(|mount| mount.ends_with(":/motor-cache")));
            assert_eq!((read_only, read_write), mounts(&plain));
        },
    );
}

#[test]
fn prepared_units_get_only_their_own_sockets_and_the_forwarder() {
    let f = Fixture::new();
    let tree = cargo_fixture(&f.workspace);
    let cache = FakeCache::new();
    cache.store.put_object(&stored_sccache("k"), b"cached");
    let (job_port, writing_port, writing_ccache_port) = (free_port(), free_port(), free_port());
    let reads = cache.transport(&[(Tool::Sccache, job_port)]);
    let writes = cache
        .transport(&[
            (Tool::Sccache, writing_port),
            (Tool::Ccache, writing_ccache_port),
        ])
        .job_write(true);
    let acls = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let log = acls.clone();
    crate::systemd::with_process_hook(
        Box::new(move |command| {
            let arguments: Vec<String> = command
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect();
            let program = command.get_program().to_string_lossy().into_owned();
            if program.ends_with("setfacl")
                || (program.ends_with("sudo")
                    && arguments
                        .get(1)
                        .is_some_and(|name| name.ends_with("setfacl")))
            {
                log.lock().unwrap().push(arguments);
            }
            fake_privileged_output(command).unwrap_or_else(|| command.output())
        }),
        || {
            let plain = prepare_job(&f, &tree, None);
            let job = prepare_job(&f, &tree, Some(&reads));
            let writing = prepare_other_job(&f, &writes);
            let job_sockets = job.runtime.0.join("gateway");
            let writing_sockets = writing.runtime.0.join("gateway");
            let job_tools = job.runtime.0.join("tools");

            // The job sees its own socket directory and the tool directory,
            // which carries the forwarder although this role has no shared
            // compile cache. Nothing else of its mounts changes.
            let gateway_mount = bind(&job_sockets, Path::new("/motor-gateway")).unwrap();
            let tools_mount = bind(&job_tools, Path::new("/motor-tools")).unwrap();
            assert!(job.read_only.contains(&gateway_mount));
            assert!(job.read_only.contains(&tools_mount));
            let (mut read_only, read_write) = mounts(&job);
            let neutral = |mount: &str| mount.replace(&word(&job.runtime.0).unwrap(), "<RUNTIME>");
            read_only.retain(|mount| {
                *mount != neutral(&gateway_mount) && *mount != neutral(&tools_mount)
            });
            assert_eq!((read_only, read_write), mounts(&plain));
            assert_eq!(job.path, format!("/motor-tools:{}", plain.path));
            assert!(plain.cache_forwarders.is_empty());
            assert!(plain.runtime.2.get().is_none());
            assert!(!plain.runtime.0.join("gateway").exists());
            assert!(!plain.runtime.0.join("tools").exists());
            let forwarder = job_tools.join("cache-forwarder");
            assert_eq!(
                fs::metadata(&forwarder).unwrap().permissions().mode() & 0o777,
                0o755
            );
            assert_eq!(
                job.cache_forwarders,
                [Forwarder::new(Tool::Sccache, job_port)]
            );
            assert_eq!(
                writing.cache_forwarders,
                [
                    Forwarder::new(Tool::Sccache, writing_port),
                    Forwarder::new(Tool::Ccache, writing_ccache_port)
                ]
            );

            // A job's sockets only read, except sccache's in a job that may
            // write the cache.
            let endpoints = |sandbox: &Sandbox| {
                sandbox
                    .runtime
                    .2
                    .get()
                    .unwrap()
                    .listeners()
                    .iter()
                    .map(|listener| (listener.binding().tool(), listener.binding().endpoint()))
                    .collect::<Vec<_>>()
            };
            assert_eq!(endpoints(&job), [(Tool::Sccache, Endpoint::Read)]);
            assert_eq!(
                endpoints(&writing),
                [
                    (Tool::Sccache, Endpoint::JobCreate),
                    (Tool::Ccache, Endpoint::Read)
                ]
            );

            // Neither unit's mounts name the other's runtime directory.
            let all = |sandbox: &Sandbox| {
                sandbox
                    .read_only
                    .iter()
                    .chain(&sandbox.read_write)
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let job_runtime = word(&job.runtime.0).unwrap();
            let writing_runtime = word(&writing.runtime.0).unwrap();
            assert!(all(&job)
                .iter()
                .all(|mount| !mount.contains(&writing_runtime)));
            assert!(all(&writing)
                .iter()
                .all(|mount| !mount.contains(&job_runtime)));
            assert!(all(&writing)
                .contains(&bind(&writing_sockets, Path::new("/motor-gateway")).unwrap()));

            // The job account may connect to nothing but the sockets: one
            // grant per unit, naming exactly its own.
            let acls = acls.lock().unwrap().clone();
            let job_grants: Vec<_> = acls.iter().filter(|acl| names(acl, &job_sockets)).collect();
            let writing_grants: Vec<_> = acls
                .iter()
                .filter(|acl| names(acl, &writing_sockets))
                .collect();
            assert_eq!(job_grants.len(), 1, "{acls:?}");
            assert_eq!(writing_grants.len(), 1, "{acls:?}");
            let tail = |acl: &Vec<String>| {
                let start = acl.iter().position(|argument| argument == "-P").unwrap();
                acl[start..].to_vec()
            };
            assert_eq!(
                tail(job_grants[0]),
                [
                    "-P".to_string(),
                    "-m".into(),
                    "u:motor-job:rw".into(),
                    "--".into(),
                    job_sockets.join("sccache.sock").to_str().unwrap().into(),
                ]
            );
            assert_eq!(
                tail(writing_grants[0]),
                [
                    "-P".to_string(),
                    "-m".into(),
                    "u:motor-job:rw".into(),
                    "--".into(),
                    writing_sockets
                        .join("sccache.sock")
                        .to_str()
                        .unwrap()
                        .into(),
                    writing_sockets.join("ccache.sock").to_str().unwrap().into(),
                ]
            );
            // The job reads through its forwarder; its read socket refuses a
            // PUT, and its socket directory holds no other socket.
            let mut entries: Vec<_> = fs::read_dir(&job_sockets)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            entries.sort();
            assert_eq!(entries, ["sccache.sock"]);
            let script = format!(
                "{}{}exit 3",
                request(job_port, "GET", &s3_path("k"), ""),
                request(job_port, "PUT", &s3_path("job-write"), "nope"),
            );
            let (code, stdout) =
                start_unit_shell(&job, &script, &forwarder, &job_sockets, &f.workspace).finish();
            assert_eq!(code, Some(3), "{stdout}");
            assert!(stdout.starts_with("HTTP/1.1 200 OK\r\n"), "{stdout}");
            assert!(stdout.contains("\r\n\r\ncached"), "{stdout}");
            assert!(stdout.contains("HTTP/1.1 403 "), "{stdout}");

            assert!(cache.store.seen().iter().all(|seen| seen.method != "PUT"));

            // Reclaiming a unit's runtime directory stops its sockets.
            let job_socket = job_sockets.join("sccache.sock");
            drop(job);
            assert!(!job_socket.exists());
        },
    );
}

#[test]
fn a_job_that_kills_its_forwarder_affects_only_itself() {
    let f = Fixture::new();
    let cache = FakeCache::new();
    cache.store.put_object(&stored_sccache("k"), b"cached");
    let forwarder = prepare_cache_forwarder(&f.state).unwrap();
    let (port_a, port_b) = (free_port(), free_port());
    let sockets_a = cache
        .transport(&[(Tool::Sccache, port_a)])
        .open(&f.scratch.join("gateway-a"), "job-a")
        .unwrap();
    let sockets_b = cache
        .transport(&[(Tool::Sccache, port_b)])
        .open(&f.scratch.join("gateway-b"), "job-b")
        .unwrap();
    let job_a = with_forwarders(f.command_sandbox(), sockets_a.forwarders());
    let job_b = with_forwarders(f.command_sandbox(), sockets_b.forwarders());
    let ready = f.scratch.join("b-ready");
    let go = f.scratch.join("b-go");
    // Job B's forwarder is up before job A kills its own, and B reads only
    // after A has finished.
    let b = start_unit_shell(
        &job_b,
        &format!(
            "touch '{}'; for i in $(seq 600); do test -e '{}' && break; sleep 0.05; done; {}exit 7",
            ready.display(),
            go.display(),
            request(port_b, "GET", &s3_path("k"), "")
        ),
        &forwarder,
        &f.scratch.join("gateway-b"),
        &f.workspace,
    );
    let started = Instant::now();
    while !ready.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "job B never started"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let (code, stdout) = start_unit_shell(
        &job_a,
        &format!(
            "{KILL_OWN_FORWARDER}for i in $(seq 100); do if ! (exec 3<>/dev/tcp/127.0.0.1/{port_a}) 2>/dev/null; then echo uncached; exit 7; fi; sleep 0.05; done; echo forwarder-alive; exit 99"
        ),
        &forwarder,
        &f.scratch.join("gateway-a"),
        &f.workspace,
    )
    .finish();
    // A killed exactly its own forwarder, lost its cache, and kept the exit
    // status its command chose.
    assert_eq!(code, Some(7), "{stdout}");
    assert_eq!(stdout, "killed\nuncached\n");
    fs::write(&go, "").unwrap();
    let (code, stdout) = b.finish();
    assert_eq!(code, Some(7), "{stdout}");
    assert!(stdout.starts_with("HTTP/1.1 200 OK\r\n"), "{stdout}");
    assert!(stdout.contains("\r\n\r\ncached"), "{stdout}");
    assert_eq!(cache.gateway.stats(Tool::Sccache).hits, 1);
}

#[test]
fn a_job_whose_forwarder_port_is_taken_runs_uncached_with_its_exit_code() {
    let f = Fixture::new();
    let cache = FakeCache::new();
    cache.store.put_object(&stored_sccache("k"), b"cached");
    let forwarder = prepare_cache_forwarder(&f.state).unwrap();
    // Something else of job A already holds its forwarder's port.
    let occupier = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port_a = occupier.local_addr().unwrap().port();
    let port_b = free_port();
    let sockets_a = cache
        .transport(&[(Tool::Sccache, port_a)])
        .open(&f.scratch.join("gateway-a"), "job-a")
        .unwrap();
    let sockets_b = cache
        .transport(&[(Tool::Sccache, port_b)])
        .open(&f.scratch.join("gateway-b"), "job-b")
        .unwrap();
    let job_a = with_forwarders(f.command_sandbox(), sockets_a.forwarders());
    let job_b = with_forwarders(f.command_sandbox(), sockets_b.forwarders());
    let (code, stdout) = start_unit_shell(
        &job_a,
        &format!("{COUNT_OWN_FORWARDERS}echo ran; exit 5"),
        &forwarder,
        &f.scratch.join("gateway-a"),
        &f.workspace,
    )
    .finish();
    assert_eq!(code, Some(5), "{stdout}");
    assert_eq!(stdout, "forwarders=0\nran\n");
    let (code, stdout) = start_unit_shell(
        &job_b,
        &format!("{}exit 5", request(port_b, "GET", &s3_path("k"), "")),
        &forwarder,
        &f.scratch.join("gateway-b"),
        &f.workspace,
    )
    .finish();
    assert_eq!(code, Some(5), "{stdout}");
    assert!(stdout.starts_with("HTTP/1.1 200 OK\r\n"), "{stdout}");
    drop(occupier);
}

/// A job's command that tries to connect to each Unix socket in
/// `paths` and prints `connected` or the errno for each. The process changes
/// into the socket's directory first, so a long host path cannot fail the
/// connect for its length alone.
fn connect_script(paths: &[&Path]) -> String {
    let paths: Vec<_> = paths
        .iter()
        .map(|path| format!("'{}'", path.display()))
        .collect();
    format!(
        "python3 - {} <<'EOF'\nimport os, socket, sys\nfor path in sys.argv[1:]:\n    try:\n        os.chdir(os.path.dirname(path))\n        s = socket.socket(socket.AF_UNIX)\n        s.connect(os.path.basename(path))\n        print('connected')\n    except OSError as error:\n        print('errno', error.errno)\nEOF\n",
        paths.join(" ")
    )
}

/// Runs `script` in a real unit; every step names itself when it fails.
fn run_unit(
    sandbox: &Sandbox,
    script: &str,
    cwd: &Path,
) -> (std::process::ExitStatus, String, String) {
    let mut launch = sandbox
        .launch(script, cwd, &[])
        .unwrap_or_else(|error| panic!("launch unit: {error}"));
    launch
        .release()
        .unwrap_or_else(|error| panic!("release the unit's gate: {error}"));
    let mut stdout = String::new();
    let mut stderr = String::new();
    launch
        .stdout
        .read_to_string(&mut stdout)
        .unwrap_or_else(|error| panic!("read unit stdout: {error}"));
    launch
        .stderr
        .read_to_string(&mut stderr)
        .unwrap_or_else(|error| panic!("read unit stderr: {error}"));
    let status = launch
        .wait()
        .unwrap_or_else(|error| panic!("wait for unit: {error}"));
    launch.reap();
    (status, stdout, stderr)
}

#[test]
#[ignore = "requires the trusted build-server isolation gate; see motor-runner README"]
fn isolated_job_cannot_connect_to_another_jobs_write_socket() {
    let f = Fixture::new();
    let tree = cargo_fixture(&f.workspace);
    let cache = FakeCache::new();
    cache.store.put_object(&stored_sccache("k"), b"cached");
    let port = free_port();
    let job = prepare_job(&f, &tree, Some(&cache.transport(&[(Tool::Sccache, port)])));
    let writing = prepare_other_job(
        &f,
        &cache.transport(&[(Tool::Sccache, port)]).job_write(true),
    );
    let write_socket = writing.runtime.0.join("gateway/sccache.sock");
    assert!(write_socket.exists());
    let script = format!(
        "{}{}exit 0",
        connect_script(&[&write_socket, Path::new("/motor-gateway/sccache.sock")]),
        request(port, "GET", &s3_path("k"), "")
    );
    let (status, stdout, stderr) = run_unit(&job, &script, &f.workspace);
    assert!(status.success(), "{stdout}\n{stderr}");
    let mut lines = stdout.lines();
    // The other job's socket does not exist inside the job's root at all:
    // connecting fails before any request could be refused.
    assert_eq!(lines.next(), Some("errno 2"), "{stdout}\n{stderr}");
    // The job's own read socket and forwarder work.
    assert_eq!(lines.next(), Some("connected"), "{stdout}\n{stderr}");
    assert!(stdout.contains("HTTP/1.1 200 OK\r\n"), "{stdout}\n{stderr}");
    assert!(stdout.contains("\r\n\r\ncached"), "{stdout}\n{stderr}");
    assert!(cache.store.seen().iter().all(|seen| seen.method != "PUT"));
    restore_runner_access(&f.scratch).unwrap();
}
