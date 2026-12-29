use super::*;
use crate::isolation::{
    restore_runner_access, restore_runner_checkout_root, JavascriptInstaller, JavascriptTools,
    Sandbox, ToolchainRole,
};
use std::{
    io::{Read, Write},
    net::TcpListener,
};
use uuid::Uuid;

const DEP_MOD: &str = "module example.com/Motor/dep\n\ngo 1.17\n";
const DEP_GO: &str = "package dep\n\nconst Value = 41\n";
const MAIN_GO: &str = "package main\nimport \"example.com/Motor/dep\"\nfunc main(){ if dep.Value != 41 { panic(\"wrong dependency\") } }\n";
const MAIN_MOD: &str =
    "module client.test/go-fixture\n\ngo 1.17\n\nrequire example.com/Motor/dep v1.0.0\n";
const MAIN_SUM: &str = concat!(
    "example.com/Motor/dep v1.0.0 h1:gHBaX5uBgpm7wgT6D1YpanfawSeqGRv5cGvHoxj8efo=\n",
    "example.com/Motor/dep v1.0.0/go.mod h1:Pp7fF7i54JBV94lrTDHPgE1GJDgw78V7vCS93CY8D7Q=\n",
);
const WARNING: &str = "Go proxy preparation incomplete: proxy transport failure";

fn file_proxy(parent: &Path) -> io::Result<go_modules::Outcome> {
    let version = parent.join("go-proxy/example.com/!motor/dep/@v");
    fs::create_dir_all(&version)?;
    fs::write(version.join("v1.0.0.mod"), DEP_MOD)?;
    fs::write(version.join("v1.0.0.info"), br#"{"Version":"v1.0.0"}"#)?;
    let mut zip = zip::ZipWriter::new(fs::File::create(version.join("v1.0.0.zip"))?);
    for (name, data) in [("go.mod", DEP_MOD), ("dep.go", DEP_GO)] {
        zip.start_file(
            format!("example.com/Motor/dep@v1.0.0/{name}"),
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(data.as_bytes())?;
    }
    zip.finish()?;
    Ok(go_modules::Outcome {
        populated: true,
        advisory: None,
    })
}

struct Job {
    _scratch: ScratchDir,
    cleanup: crate::test_cleanup::Cleanup,
    checkout: std::path::PathBuf,
    mirror: std::path::PathBuf,
    target: std::path::PathBuf,
    cargo: std::path::PathBuf,
    state: std::path::PathBuf,
    tree: String,
}

impl Job {
    fn new() -> Self {
        let scratch = ScratchDir::new("isolated-linux-go-proxy");
        let root = scratch.path();
        let checkout = root.join("checkout");
        let mirror = root.join("mirror.git");
        let cargo = root.join("shared-cargo");
        let target = root.join("retained-target");
        let state = root.join("state");
        for dir in [
            checkout.join("nested"),
            cargo.join("bin"),
            cargo.join("registry"),
            target.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(cargo.join("registry/sentinel"), "shared registry sentinel").unwrap();
        fs::write(checkout.join("nested/go.mod"), MAIN_MOD).unwrap();
        fs::write(checkout.join("nested/go.sum"), MAIN_SUM).unwrap();
        fs::write(checkout.join("nested/main.go"), MAIN_GO).unwrap();
        let tree = write_tree(&checkout);
        commit(&checkout);
        workspace::git(
            root,
            &["clone", "--quiet", "--mirror", "checkout", "mirror.git"],
        )
        .unwrap();
        let mut cleanup = crate::test_cleanup::Cleanup::default();
        cleanup.capture(root);
        Self {
            _scratch: scratch,
            cleanup,
            checkout,
            mirror,
            target,
            cargo,
            state,
            tree,
        }
    }

    fn run(&self, fixture: Option<&PrepareFixture<'_>>, command: &str) -> (String, String) {
        let mut snapshot = GoSnapshot::new(host(&self.mirror), Path::new("nested"), deadline());
        snapshot.prepare_fixture = fixture;
        let sandbox = Sandbox::prepare_with_dependencies(
            Uuid::now_v7(),
            &self.state,
            self.checkout.as_path(),
            &self.target,
            &[],
            None,
            &self.state.join("slots"),
            1,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &self.tree,
            "isolated-linux-go-proxy",
            false,
            None,
            &JavascriptTools::for_role(ToolchainRole::BuildServer),
            &JavascriptInstaller::Own,
            None,
            false,
            Some(&self.cargo),
            &[],
            Some(snapshot),
        )
        .unwrap();
        let go = self.target.join(".go");
        let env = [
            ("GOCACHE".into(), go.join("build").to_str().unwrap().into()),
            (
                "GOMODCACHE".into(),
                go.join("pkg/mod").to_str().unwrap().into(),
            ),
            ("GOPATH".into(), go.to_str().unwrap().into()),
            ("GOTOOLCHAIN".into(), "local".into()),
        ];
        let mut launch = sandbox
            .launch(command, &self.checkout.join("nested"), &env)
            .unwrap();
        launch.release().unwrap();
        let mut stdout = String::new();
        let mut stderr = String::new();
        launch.stdout.read_to_string(&mut stdout).unwrap();
        launch.stderr.read_to_string(&mut stderr).unwrap();
        let status = launch.wait().unwrap();
        launch.reap();
        assert!(
            status.success(),
            "{status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        restore_runner_access(&self.checkout).unwrap();
        restore_runner_checkout_root(&self.checkout).unwrap();
        (stdout, stderr)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cleanup.finish();
    }
}

fn commit(repo: &Path) {
    workspace::git(
        repo,
        &[
            "-c",
            "user.name=Motor test",
            "-c",
            "user.email=motor@test.invalid",
            "commit",
            "--quiet",
            "-m",
            "Go fixture",
        ],
    )
    .unwrap();
}

#[test]
#[ignore = "operator only: requires systemd isolation, the motor-job account and image Go"]
fn isolated_linux_go_proxy_builds_without_network_or_credentials() {
    let mut job = Job::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let fixture = |objects: HostPath<'_>, tree: &str, cwd: &Path, parent: HostPath<'_>| {
        assert_eq!(objects.as_path(), job.mirror);
        assert_eq!(tree, job.tree);
        assert_eq!(cwd, Path::new("nested"));
        let home = parent.as_path();
        assert!(!home.parent().unwrap().join("output/stderr").exists());
        assert!(fs::read_dir(home)?.next().is_none());
        file_proxy(home)
    };
    let (stdout, stderr) = job.run(Some(&fixture), &format!(r#"
        set -eu
        test "$GOPROXY" = file:///motor-home/go-proxy
        test -z "${{SSH_AUTH_SOCK-}}" && test ! -e "$HOME/.netrc"
        test ! -e /etc/resolv.conf
        if timeout 3 bash -c 'true >/dev/tcp/127.0.0.1/{port}' 2>/dev/null; then
            echo 'offline job reached the host listener' >&2
            exit 1
        fi
        awk 'NR > 1 {{ exit 1 }}' /proc/net/route
        test ! -e "$GOMODCACHE"
        if GOPROXY=off GOMODCACHE="$TMPDIR/fresh" go build -o "$TMPDIR/negative" . >"$TMPDIR/error" 2>&1; then
            echo 'empty module cache built without the file proxy' >&2
            exit 1
        fi
        grep -q 'module lookup disabled by GOPROXY=off' "$TMPDIR/error"
        go build -o "$TMPDIR/client" .
        "$TMPDIR/client"
        echo 'built via isolated Go proxy'
    "#));
    assert_eq!(stdout, "built via isolated Go proxy\n");
    assert!(!stderr.contains("warning:"), "{stderr}");

    let unavailable = |_: HostPath<'_>, _: &str, _: &Path, _: HostPath<'_>| {
        Ok(go_modules::Outcome {
            populated: false,
            advisory: Some(WARNING.into()),
        })
    };
    let (stdout, stderr) = job.run(
        Some(&unavailable),
        r#"
        set -eu
        test "$GOPROXY" = off
        test ! -e "$HOME/go-proxy"
        echo 'unrelated command still works'
        go build -o "$TMPDIR/client" .
        "$TMPDIR/client"
    "#,
    );
    assert_eq!(stdout, "unrelated command still works\n");
    assert_eq!(
        stderr.lines().next(),
        Some(format!("warning: {WARNING}.").as_str())
    );
    assert_eq!(stderr.matches(WARNING).count(), 1);
    assert_eq!(
        workspace::git(&job.checkout, &["status", "--porcelain"]).unwrap(),
        ""
    );

    let vendor = job.checkout.join("nested/vendor");
    let dep = vendor.join("example.com/Motor/dep");
    fs::create_dir_all(&dep).unwrap();
    fs::write(dep.join("dep.go"), DEP_GO).unwrap();
    fs::write(
        vendor.join("modules.txt"),
        "# example.com/Motor/dep v1.0.0\n## explicit; go 1.17\nexample.com/Motor/dep\n",
    )
    .unwrap();
    job.tree = write_tree(&job.checkout);
    commit(&job.checkout);
    workspace::git(&job.mirror, &["fetch", "--quiet", "origin"]).unwrap();
    let (_, stderr) = job.run(
        None,
        r#"
        set -eu
        test "$GOPROXY" = off
        test ! -e "$HOME/go-proxy"
        GOMODCACHE="$TMPDIR/empty" go build -o "$TMPDIR/vendor-build" .
        "$TMPDIR/vendor-build"
    "#,
    );
    assert!(!stderr.contains(WARNING), "{stderr}");
    assert_eq!(
        workspace::git(&job.checkout, &["status", "--porcelain"]).unwrap(),
        ""
    );
    assert_eq!(fs::read_dir(&job.cargo).unwrap().count(), 2);
    assert_eq!(fs::read_dir(job.cargo.join("bin")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(job.cargo.join("registry")).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(job.cargo.join("registry/sentinel")).unwrap(),
        "shared registry sentinel"
    );
}
