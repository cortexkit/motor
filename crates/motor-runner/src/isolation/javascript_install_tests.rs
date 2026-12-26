use super::*;
use cortexkit_test_support::ScratchDir;
use std::os::unix::{fs::symlink, process::ExitStatusExt};

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn make_pipe(path: &Path) {
    let name = c_name(path.as_os_str()).unwrap();
    // SAFETY: the name ends in NUL.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

/// Files in an install get their owner back, and nothing outside it is touched.
/// Without root the owner can't change here, but the same step sets modes, which
/// show where it went.
#[test]
fn taking_an_install_back_follows_no_link_and_drops_odd_modes() {
    let scratch = ScratchDir::new("js-own-tree");
    let outside = scratch.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("secret"), "secret").unwrap();
    set_mode(&outside.join("secret"), 0o400);
    let tree = scratch.join("node_modules");
    fs::create_dir_all(tree.join("dep/bin")).unwrap();
    fs::write(tree.join("dep/bin/tool"), "tool").unwrap();
    set_mode(&tree.join("dep/bin/tool"), 0o4555);
    fs::write(tree.join("dep/index.js"), "x").unwrap();
    set_mode(&tree.join("dep/index.js"), 0o444);
    set_mode(&tree.join("dep/bin"), 0o1777);
    symlink(&outside, tree.join("folder")).unwrap();
    symlink(outside.join("secret"), tree.join("file")).unwrap();
    symlink("../../../missing", tree.join("nowhere")).unwrap();

    own_tree(&owner::directory(&tree).unwrap(), Account::runner()).unwrap();
    assert_eq!(mode(&outside.join("secret")), 0o400);
    assert_eq!(mode(&tree.join("dep/bin/tool")), 0o755);
    assert_eq!(mode(&tree.join("dep/bin")), 0o777);
    assert_eq!(mode(&tree.join("dep/index.js")), 0o644);
}

#[test]
fn a_second_name_a_pipe_and_endless_nesting_refuse_an_install() {
    let scratch = ScratchDir::new("js-own-refused");
    let own = |tree: &Path| {
        own_tree(&owner::directory(tree).unwrap(), Account::runner())
            .unwrap_err()
            .to_string()
    };

    let linked = scratch.join("linked");
    fs::create_dir(&linked).unwrap();
    let outside = scratch.join("outside");
    fs::write(&outside, "x").unwrap();
    set_mode(&outside, 0o444);
    fs::hard_link(&outside, linked.join("a")).unwrap();
    // Whatever comes after the refused file is still made the runner's.
    fs::write(linked.join("b"), "x").unwrap();
    set_mode(&linked.join("b"), 0o444);
    assert_eq!(own(&linked), "a has more than one name");
    assert_eq!(mode(&outside), 0o444);
    assert_eq!(mode(&linked.join("b")), 0o644);

    let special = scratch.join("special");
    fs::create_dir(&special).unwrap();
    make_pipe(&special.join("pipe"));
    assert_eq!(own(&special), "pipe is neither a file, a folder nor a link");

    let deep = scratch.join("deep");
    fs::create_dir(&deep).unwrap();
    nest(&deep, MAX_DEPTH + 1);
    assert!(own(&deep).ends_with("is nested too deeply"));
    remove_tree(&owner::directory(&scratch).unwrap(), c"deep").unwrap();
}

#[test]
fn an_accepted_install_fits_into_boats_quota_walk() {
    let scratch = ScratchDir::new("js-depth");
    let tree = scratch.join("node_modules");
    fs::create_dir(&tree).unwrap();
    // `nest` adds a last folder, and node_modules itself counts as well.
    nest(&tree, MAX_DEPTH - 2);
    own_tree(&owner::directory(&tree).unwrap(), Account::runner()).unwrap();
    // The walk's own limit, with room for the folders above node_modules.
    const _: () = assert!(MAX_DEPTH + 8 <= 128);
}

/// Makes `depth` folders inside each other, which a path couldn't name.
fn nest(root: &Path, depth: usize) {
    let mut folder = owner::directory(root).unwrap();
    for _ in 0..depth {
        folder = make_folder(&folder, c"d", 0o755).unwrap();
    }
    make_directory(&folder, c"last", 0o755).unwrap();
}

/// The nesting is far beyond the open files and the stack a thread of the runner
/// has, and beyond the longest path.
#[test]
fn removing_a_tree_follows_no_link_and_ends_at_any_depth() {
    let scratch = ScratchDir::new("js-remove-tree");
    let outside = scratch.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("kept"), "x").unwrap();
    let parent = owner::directory(&scratch).unwrap();

    let tree = scratch.join("node_modules");
    fs::create_dir_all(tree.join("a/b/c")).unwrap();
    fs::write(tree.join("a/b/c/file"), "x").unwrap();
    symlink(&outside, tree.join("a/link")).unwrap();
    symlink(&outside, tree.join("link")).unwrap();
    make_pipe(&tree.join("a/pipe"));
    nest(&tree, 20_000);
    remove_tree(&parent, MODULES).unwrap();
    assert!(fs::symlink_metadata(&tree).is_err());

    // A link of that name goes, not what it leads to.
    symlink(&outside, &tree).unwrap();
    remove_tree(&parent, MODULES).unwrap();
    assert!(fs::symlink_metadata(&tree).is_err());
    assert_eq!(fs::read(outside.join("kept")).unwrap(), b"x");
    remove_tree(&parent, MODULES).unwrap();
}

/// A walk that goes on after its preparation was stopped would keep the runner
/// from accepting other jobs.
#[test]
fn a_stopped_preparation_ends_every_walk() {
    use crate::setup_control::{scope, SetupControl, StopReason};
    let scratch = ScratchDir::new("js-walk-stop");
    let tree = scratch.join("node_modules");
    fs::create_dir_all(tree.join("dep")).unwrap();
    fs::write(tree.join("dep/index.js"), "x").unwrap();
    let parent = owner::directory(&scratch).unwrap();
    let modules = owner::directory(&tree).unwrap();
    let tracked = JavascriptTree {
        paths: Vec::new(),
        tracked_node_modules: BTreeSet::new(),
        objects: BTreeMap::from([(
            PathBuf::from("file"),
            JavascriptObject {
                mode: "100644".into(),
                kind: "blob".into(),
                id: String::new(),
            },
        )]),
        manifests: BTreeMap::new(),
        pnpm_workspaces: BTreeMap::new(),
        logical_root: None,
    };
    let control = std::sync::Arc::new(SetupControl::new());
    control.stop(StopReason::Limit);
    scope(control, || {
        for walk in [
            own_tree(&modules, Account::runner()),
            remove_tree(&parent, MODULES),
            let_others_read(&parent, &tracked),
        ] {
            assert_eq!(walk.unwrap_err().kind(), io::ErrorKind::Interrupted);
        }
    });
    assert!(tree.join("dep/index.js").exists());
    remove_tree(&parent, MODULES).unwrap();
    assert!(!tree.exists());
}

#[test]
fn tracked_files_become_readable_for_others_and_links_are_left_alone() {
    let scratch = ScratchDir::new("js-readable");
    let checkout = scratch.join("checkout");
    let outside = scratch.join("outside");
    fs::create_dir_all(checkout.join("packages/a")).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("package.json"), "{}").unwrap();
    set_mode(&outside.join("package.json"), 0o600);
    for file in ["package.json", "packages/a/package.json", "tool"] {
        fs::write(checkout.join(file), "{}").unwrap();
        set_mode(&checkout.join(file), 0o600);
    }
    set_mode(&checkout.join("tool"), 0o700);
    // Not tracked, so nothing the install needs.
    fs::write(checkout.join("notes"), "private").unwrap();
    set_mode(&checkout.join("notes"), 0o600);
    // An earlier job put links where tracked files were.
    symlink(&outside, checkout.join("swapped")).unwrap();
    symlink(outside.join("package.json"), checkout.join("linked")).unwrap();
    set_mode(&checkout.join("packages/a"), 0o700);

    let object = |mode: &str, kind: &str| JavascriptObject {
        mode: mode.into(),
        kind: kind.into(),
        id: String::new(),
    };
    let mut objects = BTreeMap::new();
    for (path, mode, kind) in [
        ("", "040000", "tree"),
        ("linked", "100644", "blob"),
        ("missing", "100644", "blob"),
        ("package.json", "100644", "blob"),
        ("packages", "040000", "tree"),
        ("packages/a", "040000", "tree"),
        ("packages/a/package.json", "100644", "blob"),
        ("swapped", "040000", "tree"),
        ("swapped/package.json", "100644", "blob"),
        ("tool", "100755", "blob"),
    ] {
        objects.insert(PathBuf::from(path), object(mode, kind));
    }
    let tracked = JavascriptTree {
        paths: Vec::new(),
        tracked_node_modules: BTreeSet::new(),
        objects,
        manifests: BTreeMap::new(),
        pnpm_workspaces: BTreeMap::new(),
        logical_root: None,
    };
    let_others_read(&owner::directory(&checkout).unwrap(), &tracked).unwrap();
    assert_eq!(mode(&checkout.join("package.json")), 0o604);
    assert_eq!(mode(&checkout.join("packages/a/package.json")), 0o604);
    assert_eq!(mode(&checkout.join("packages/a")), 0o705);
    assert_eq!(mode(&checkout.join("tool")), 0o705);
    assert_eq!(mode(&checkout.join("notes")), 0o600);
    assert_eq!(mode(&outside.join("package.json")), 0o600);
}

/// Answers `id` for the job and setup accounts from a table of
/// (user, uid, group names). A user that isn't listed doesn't exist.
fn with_accounts<T>(accounts: &[(&'static str, u32, &'static str)], test: impl FnOnce() -> T) -> T {
    let accounts = accounts.to_vec();
    crate::systemd::with_process_hook(
        Box::new(move |command| {
            assert_eq!(command.get_program(), "/usr/bin/id");
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_str().unwrap().to_owned())
                .collect();
            let found = accounts.iter().find(|(user, _, _)| *user == args[1]);
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(i32::from(found.is_none()) << 8),
                stdout: found.map_or_else(Vec::new, |(_, uid, groups)| {
                    if args[0] == "-nG" {
                        format!("{groups}\n").into_bytes()
                    } else {
                        format!("{uid}\n").into_bytes()
                    }
                }),
                stderr: Vec::new(),
            })
        }),
        test,
    )
}

#[test]
fn a_missing_setup_account_is_named_and_one_with_other_groups_is_refused() {
    // Numbers that can't be the account the tests run as.
    let (job, setup) = (4_000_001, 4_000_002);
    let refusal = |accounts: &[(&'static str, u32, &'static str)]| {
        with_accounts(accounts, setup_account)
            .unwrap_err()
            .to_string()
    };
    let missing = refusal(&[("motor-job", job, "motor-job")]);
    assert!(
        missing.starts_with("this machine has no account motor-setup"),
        "{missing}"
    );
    for (accounts, reason) in [
        (
            [
                ("motor-job", job, "motor-job"),
                ("motor-setup", setup, "motor-setup motor-job"),
            ],
            "in its own group only",
        ),
        (
            [
                ("motor-job", job, "motor-job motor-setup"),
                ("motor-setup", setup, "motor-setup"),
            ],
            "must not be in the group of motor-setup",
        ),
        (
            [
                ("motor-job", setup, "motor-job"),
                ("motor-setup", setup, "motor-setup"),
            ],
            "must not have the user id of motor-job",
        ),
        (
            [
                ("motor-job", job, "motor-job"),
                ("motor-setup", 0, "motor-setup"),
            ],
            "must differ from root",
        ),
    ] {
        let error = refusal(&accounts);
        assert!(error.contains(reason), "{error}");
    }
    let account = with_accounts(
        &[
            ("motor-job", job, "motor-job"),
            ("motor-setup", setup, "motor-setup"),
        ],
        setup_account,
    )
    .unwrap();
    assert_eq!((account.uid, account.gid), (setup, setup));
}

/// A machine image can number the account differently from the one that filled
/// the store on a kept disk.
#[test]
fn a_store_of_another_account_is_emptied_before_use() {
    let scratch = ScratchDir::new("js-store-owner");
    let config = Config::new(scratch.join("state"), "main");
    // The store belongs to whoever runs the tests. Without root it can't be given
    // to someone else afterwards, so that step fails, after the emptying.
    let installer = |account: Account| JavascriptInstaller::Confined {
        config: &config,
        account,
    };
    let cache = scratch.join("cache");
    fs::create_dir(&cache).unwrap();
    let own = Account::runner();
    let store = installer(own).prepare_store(&cache).unwrap();
    assert_eq!(store, cache.join("store"));
    fs::write(store.join("package"), "x").unwrap();
    installer(own).prepare_store(&cache).unwrap();
    assert!(store.join("package").exists(), "the same account keeps it");

    let other = Account {
        uid: 4_000_001,
        gid: 4_000_001,
    };
    let _ = installer(other).prepare_store(&cache);
    assert!(!store.join("package").exists());
}

/// Runs the script that lets npm and pnpm work on a read-only checkout, with a
/// Node whose every chmod fails with a chosen error.
#[test]
fn only_a_read_only_regular_file_may_keep_its_mode() {
    let scratch = ScratchDir::new("js-chmod-script");
    let file = scratch.join("file");
    let folder = scratch.join("folder");
    fs::write(&file, "x").unwrap();
    fs::create_dir(&folder).unwrap();
    let script = scratch.join(CHMOD_SCRIPT_NAME);
    fs::write(&script, CHMOD_SCRIPT).unwrap();
    let failing = scratch.join("failing.cjs");
    fs::write(
        &failing,
        r#"
const fs = require('node:fs');
const promises = require('node:fs/promises');
const fail = () => Object.assign(new Error('no'), { code: process.env.CHMOD_ERROR });
for (const name of ['chmod', 'fchmod', 'lchmod']) {
  fs[name] = (target, mode, done) => process.nextTick(done, fail());
  fs[name + 'Sync'] = () => { throw fail(); };
}
promises.chmod = promises.lchmod = async () => { throw fail(); };
const open = promises.open;
promises.open = async (...args) => {
  const handle = await open(...args);
  const prototype = Object.getPrototypeOf(handle);
  if (!prototype.failing) prototype.chmod = async () => { throw fail(); };
  prototype.failing = true;
  return handle;
};
"#,
    )
    .unwrap();
    let probe = scratch.join("probe.mjs");
    fs::write(
        &probe,
        r#"
import fs, { chmod, chmodSync, fchmod, fchmodSync, lchmod, lchmodSync, promises } from 'node:fs';
import direct, { chmod as promised, lchmod as promisedLink, open } from 'node:fs/promises';
import { promisify } from 'node:util';
const [, , file, folder] = process.argv;
for (const [kind, target] of [['file', file], ['folder', folder], ['missing', file + '-missing']]) {
  const calls = [
    () => chmodSync(target, 0o755),
    () => lchmodSync(target, 0o755),
    () => promisify(chmod)(target, 0o755),
    () => promisify(lchmod)(target, 0o755),
    () => promised(target, 0o755),
    () => promisedLink(target, 0o755),
    () => promises.chmod(target, 0o755),
    () => direct.chmod(target, 0o755),
  ];
  let descriptor, handle;
  if (kind !== 'missing') {
    descriptor = fs.openSync(target, 'r');
    handle = await open(target);
    calls.push(
      () => fchmodSync(descriptor, 0o755),
      () => promisify(fchmod)(descriptor, 0o755),
      () => handle.chmod(0o755),
    );
  }
  const results = [];
  for (const call of calls) {
    try { await call(); results.push('done'); } catch (error) { results.push(error.code); }
  }
  if (handle) { await handle.close(); fs.closeSync(descriptor); }
  console.log(kind, [...new Set(results)].join(' '));
}
"#,
    )
    .unwrap();
    for (error, expected) in [
        ("EROFS", "file done\nfolder EROFS\nmissing EROFS\n"),
        ("EPERM", "file EPERM\nfolder EPERM\nmissing EPERM\n"),
    ] {
        let output = Command::new("node")
            .arg("--require")
            .arg(&failing)
            .arg("--require")
            .arg(&script)
            .arg(&probe)
            .args([&file, &folder])
            .env("CHMOD_ERROR", error)
            .env_remove("NODE_OPTIONS")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
