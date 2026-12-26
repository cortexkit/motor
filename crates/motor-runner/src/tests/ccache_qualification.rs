//! Real ccache against the production HTTP adapter and forwarder, on this host
//! rather than in a sandbox: its private cache path is translated to a fixture
//! path explicitly.
use super::*;
use crate::remote_cache::ccache;
use crate::remote_cache::gateway::{tests::TENANT, Adapter, Tool};
use crate::remote_cache::transport::tests::{
    forwarder_binary, free_port, http, start_forwarder, FakeCache,
};
use crate::remote_cache::transport::Forwarder;
use std::process::Command;

fn compile(workspace: &Path, env: &BTreeMap<String, String>, cached: bool) -> Vec<i32> {
    [
        ("cc", "unit.c", "unit.o"),
        ("c++", "unit.cpp", "unit-cpp.o"),
    ]
    .iter()
    .map(|(compiler, source, object)| {
        let mut command = Command::new(if cached { "ccache" } else { compiler });
        if cached {
            command.arg(compiler);
        }
        let output = command
            .arg("-g")
            .arg(format!("-fdebug-prefix-map={}=.", workspace.display()))
            .args(["-c", source, "-o", object])
            .current_dir(workspace)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .envs(env)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.status.code().unwrap()
    })
    .collect()
}

fn stats(env: &BTreeMap<String, String>) -> Vec<u8> {
    let output = Command::new("ccache")
        .arg("--print-stats")
        .envs(env)
        .output()
        .unwrap();
    assert!(output.status.success());
    output.stdout
}

/// Serves cache writes, which no job socket does, so a test can fill the store.
fn serve_writes(cache: &FakeCache, socket: &Path) {
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let gateway = cache.gateway.clone();
    let binding = gateway.write_binding(TENANT, Tool::Ccache, Adapter::Http);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            if let Some(serve) = gateway.admit_connection(&binding, stream) {
                tokio::spawn(serve);
            }
        }
    });
}

#[test]
#[ignore = "requires pinned ccache 4.12.3 and native C/C++ compilers on the build server"]
fn pinned_ccache_private_reader_hits_http_remote() {
    // The cache owns a separate Tokio runtime, which must outlive block_on and
    // be dropped in this synchronous context, including on an assertion panic.
    let cache = FakeCache::new();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert!(ccache::installed(
            crate::remote_cache::provisioning::HostRole::BuildServer
        ));
        let f = Fixture::new();
        let [seed, reader, uncached] = ["seed", "reader", "uncached"].map(|name| {
            let workspace = f.scratch.join(format!("{name}-workspace"));
            fs::create_dir_all(&workspace).unwrap();
            fs::write(
                workspace.join("unit.c"),
                "int answer(void) { return 42; }\n",
            )
            .unwrap();
            fs::write(
                workspace.join("unit.cpp"),
                "int cpp_answer() { return 43; }\n",
            )
            .unwrap();
            workspace
        });
        let binary = forwarder_binary(&f.scratch);
        let environment = |port, workspace: &Path, private: &str| {
            let mut env = ccache::environment(
                &Forwarder::new(Tool::Ccache, port),
                workspace.to_str().unwrap(),
            );
            let directory = f.scratch.join(private);
            env.insert("CCACHE_DIR".into(), directory.to_string_lossy().into());
            env
        };

        let write_port = free_port();
        let writes = f.scratch.join("ccache-writes");
        fs::create_dir(&writes).unwrap();
        serve_writes(&cache, &writes.join("ccache.sock"));
        let (status, _write_forwarder) =
            start_forwarder(&binary, &writes, write_port, "ccache.sock");
        assert!(status.success());
        let mut seed_env = environment(write_port, &seed, "seed-private-cache");
        let storage = seed_env.get_mut("CCACHE_REMOTE_STORAGE").unwrap();
        *storage = storage.strip_suffix("|read-only").unwrap().to_owned();
        compile(&seed, &seed_env, true);
        let seed_stats = ccache::statistics(&stats(&seed_env)).unwrap();
        assert!(seed_stats["remote_storage_write"] > 0, "{seed_stats:?}");

        let port = free_port();
        let sockets = f.scratch.join("ccache-job");
        let _sockets = cache
            .transport(&[(Tool::Ccache, port)])
            .open(&sockets, "reader")
            .unwrap();
        let (status, _read_forwarder) = start_forwarder(&binary, &sockets, port, "ccache.sock");
        assert!(status.success());
        let reader_env = environment(port, &reader, "reader-private-cache");
        let plain = compile(&uncached, &BTreeMap::new(), false);
        let cached = compile(&reader, &reader_env, true);
        assert_eq!(cached, plain);
        for object in ["unit.o", "unit-cpp.o"] {
            assert_eq!(
                fs::read(reader.join(object)).unwrap(),
                fs::read(uncached.join(object)).unwrap()
            );
        }
        let reader_stats = ccache::statistics(&stats(&reader_env)).unwrap();
        assert!(reader_stats[ccache::REMOTE_HIT] >= 2, "{reader_stats:?}");
        assert_eq!(reader_stats[ccache::REMOTE_ERROR], 0);
        assert_eq!(reader_stats[ccache::REMOTE_TIMEOUT], 0);
        assert_eq!(reader_stats["local_storage_hit"], 0);
        assert_eq!(reader_stats["local_storage_write"], 0);
        assert_eq!(reader_stats["remote_storage_write"], 0);
        assert_eq!(http(port, "PUT", "/job-write", b"refused").unwrap().0, 403);
    });
}
