//! How a JavaScript package manager is started to install a project's locked
//! dependencies.
//!
//! The manager reads the repository: its lockfile, its `.npmrc`, its workspace
//! settings. Motor passes the options that stop the known ways to run a
//! project's code, but a lockfile can still name any folder of the machine, and
//! a setting nobody thought of or a bug in the manager can do more. So the
//! manager is treated like the job itself. A runner that is root starts it in a
//! unit of its own (see [`Confinement`]):
//!
//! - as the account `motor-setup`, which shares no group with the runner or the
//!   job;
//! - with the checkout read-only. It can write only to the `node_modules`
//!   folders of the project and its workspace members, which the runner makes and
//!   hands over beforehand, and to a package store that only installs with the
//!   same inputs use;
//! - without the runner's state, other caches, `/run` and home folders in view.
//!
//! What the manager leaves behind is as untrusted as what a job leaves behind,
//! and the runner that goes on to use it is root. The runner therefore opens
//! everything relative to a folder it already holds, never follows a link, and
//! takes the files back only when each has a single name and is a plain file,
//! a folder or a link. It never opens anything inside the package store.
//!
//! The names of the handed-over folders can't change meanwhile: they are in
//! folders that only the runner may write to, and no job runs in a checkout that
//! is being prepared.

use super::*;
use crate::{
    caller_path::owner,
    engine::Config,
    sibling_snapshots::helper::{self, Confinement, Helper, UnsettledHelper, View},
};
use std::{
    ffi::{CStr, CString, OsStr, OsString},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    sync::Mutex,
};

/// The account that package managers run as. The images create it beside the
/// job's account.
const SETUP_USER: &str = "motor-setup";

const MODULES: &CStr = c"node_modules";

/// The part of a package cache that its manager may write to. The
/// folder above it stays the runner's: the runner reads and renames things
/// there, so nothing a manager made may lie there.
const STORE: &str = "store";

/// npm and pnpm make the target of every `bin` entry executable, also when it
/// already is, and fail if they can't. For a workspace member the target is a
/// file of the read-only checkout. This script, which Node loads before them,
/// lets that one error pass. It is no part of the walls around the manager: with
/// or without it, the checkout stays as it is. If Node can't load it, the
/// install fails.
const CHMOD_SCRIPT: &str = include_str!("read-only-chmod.cjs");
const CHMOD_SCRIPT_NAME: &str = "read-only-chmod.cjs";

/// Folders of any machine that package managers have no business in, besides
/// those that [`hidden_folders`] takes from the runner's configuration.
const HIDDEN: [&str; 6] = [
    "/run",
    "/home",
    "/root",
    "/Users",
    "/tenant",
    "/var/lib/motor-boat",
];

/// The daemon's variables that a package manager gets besides those that select
/// dependencies: how to reach a registry, and the language of its messages.
const PASSED_ON: [&str; 11] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "LANG",
];

/// More nesting and longer names than any package manager makes. The programs
/// that work on the checkout afterwards use whole paths, which end at 4096 bytes,
/// and Boat's disk quota looks at most 128 folders deep, counted from the checkout.
const MAX_DEPTH: usize = 120;
const MAX_PATH_BYTES: usize = 3000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Account {
    uid: u32,
    gid: u32,
}

impl Account {
    pub(super) fn runner() -> Self {
        // SAFETY: neither call has preconditions or can fail.
        unsafe {
            Self {
                uid: libc::geteuid(),
                gid: libc::getegid(),
            }
        }
    }
}

/// Looks up `motor-setup` and refuses one that isn't separate from the runner
/// and the job.
pub(crate) fn setup_account() -> io::Result<Account> {
    let uid = account_uid(SETUP_USER)?.ok_or_else(|| {
        io::Error::other(format!(
            "this machine has no account {SETUP_USER}, as which the runner installs JavaScript \
             packages; use a machine image that has it, or create it as a system account without \
             a login"
        ))
    })?;
    let groups = account_groups(SETUP_USER)?;
    validate_identity(SETUP_USER, Some(uid), groups.as_deref())?;
    let groups = groups.unwrap_or_default();
    if groups.split_whitespace().ne([SETUP_USER]) {
        return Err(io::Error::other(format!(
            "{SETUP_USER} must be in its own group only, not in: {}",
            groups.trim()
        )));
    }
    let job_groups = account_groups(USER)?.unwrap_or_default();
    if job_groups
        .split_whitespace()
        .any(|group| group == SETUP_USER)
    {
        return Err(io::Error::other(format!(
            "{USER} must not be in the group of {SETUP_USER}"
        )));
    }
    if account_uid(USER)? == Some(uid) {
        return Err(io::Error::other(format!(
            "{SETUP_USER} must not have the user id of {USER}"
        )));
    }
    let gid = crate::systemd::output(Command::new("/usr/bin/id").args(["-g", SETUP_USER]))?;
    let gid = String::from_utf8_lossy(&gid.stdout)
        .trim()
        .parse()
        .ok()
        .filter(|gid| *gid != 0)
        .ok_or_else(|| io::Error::other(format!("{SETUP_USER} has no usable primary group")))?;
    Ok(Account { uid, gid })
}

/// Lets `motor-setup` run Bun, whose folder can be in a home folder. The other
/// tools are installed for everyone.
pub(crate) fn let_setup_read_tools(tools: &JavascriptTools, account: Account) -> io::Result<()> {
    let bun = tools.bun_dir();
    if !path_is_directory_without_following(bun)?
        || readable::already_readable(bun, account.uid, false)
    {
        return Ok(());
    }
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args(["-R", "-P", "-m", &format!("u:{SETUP_USER}:rX"), "--"])
            .arg(bun),
    )
}

/// Who runs the package managers.
#[derive(Clone, Copy)]
pub(crate) enum JavascriptInstaller<'a> {
    /// `motor-setup`, in a confined unit. Every runner that is root.
    Confined {
        config: &'a Config,
        account: Account,
    },
    /// The runner's own account, in a unit that shows a sibling snapshot at the
    /// sibling's path. Only for a runner that isn't root.
    OwnUnit(&'a Config),
    /// The runner's own account, as its child. Only for a runner that isn't
    /// root, and for Motor's own fixtures where no service manager runs.
    Own,
}

impl<'a> JavascriptInstaller<'a> {
    /// A runner that isn't root can neither start a process as another account
    /// nor take files back from it, so it installs as itself.
    pub(crate) fn for_config(config: &'a Config) -> io::Result<Self> {
        match config.javascript_account {
            Some(account) => Ok(Self::Confined { config, account }),
            // SAFETY: geteuid has no preconditions and cannot fail.
            None if unsafe { libc::geteuid() } == 0 => Err(io::Error::other(format!(
                "the runner is root and hasn't looked up {SETUP_USER}, so it can't install \
                 JavaScript packages"
            ))),
            None => Ok(Self::Own),
        }
    }

    /// What the manager and, except for Bun, Node answer to `--version`.
    pub(super) fn versions(
        &self,
        command: &Command,
        install: &JavascriptInstall,
        tools: &JavascriptTools,
    ) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let Self::Confined { config, account } = self else {
            return javascript_install_versions(command, install, tools);
        };
        let version = |executable: &Path| confined_version(config, *account, tools, executable);
        let manager = version(Path::new(command.get_program()))?;
        let node = if javascript_manager(install.lockfile) == "bun" {
            Vec::new()
        } else {
            version(&tools.require("node").map_err(javascript_install_failure)?)?
        };
        Ok((manager, node))
    }

    /// Makes the part of the package cache `cache` that the manager may write
    /// to, and returns its path.
    pub(super) fn prepare_store(&self, cache: &Path) -> io::Result<PathBuf> {
        let store = cache.join(STORE);
        let Self::Confined { account, .. } = self else {
            fs::create_dir_all(store.join("home"))?;
            return Ok(store);
        };
        let cache = owner::directory(cache)?;
        // The images let the system choose the account's number. After a new image
        // the old number can be another account's, so its files aren't given on.
        if fs::symlink_metadata(&store).is_ok_and(|found| found.uid() != account.uid) {
            remove_tree(&cache, &c_name(OsStr::new(STORE))?)?;
        }
        let store_folder = make_folder(&cache, &c_name(OsStr::new(STORE))?, 0o700)?;
        // Below the store nothing is the runner's any more. The name may even be
        // a link by now, which then stays the manager's own problem.
        if make_directory(&store_folder, c"home", 0o700)? {
            change_owner(&store_folder, c"home", *account)?;
        }
        change_owner(&store_folder, c"", *account)?;
        Ok(store)
    }

    /// Runs the package manager `command` for `install`, a project of the
    /// checkout `tree`. `cache` is the folder whose store the command names.
    pub(super) fn install(
        &self,
        tree: JobTree<'_>,
        tracked: &JavascriptTree,
        install: &JavascriptInstall,
        command: &mut Command,
        cache: &Path,
    ) -> io::Result<()> {
        match self {
            Self::Own => run_javascript_manager(command),
            Self::OwnUnit(config) => helper::run(
                config,
                Helper::JavascriptInstall,
                Helper::JavascriptInstall.limit(config),
                command,
                &View::javascript(tree.host.as_path(), tree.caller),
            ),
            Self::Confined { config, account } => {
                confined_install(config, *account, tree, tracked, install, command, cache)
            }
        }
    }
}

/// The walls around a package manager of this runner.
fn confinement(config: &Config, account: Account) -> io::Result<Confinement> {
    Ok(Confinement {
        uid: account.uid,
        gid: account.gid,
        hidden: hidden_folders(config)?,
        environment: javascript_selection_environment()
            .into_iter()
            .map(|(name, _)| name)
            .chain(PASSED_ON.iter().map(OsString::from))
            .collect(),
        unset_environment: config.boat_unset_environment.clone(),
    })
}

/// Everything the runner keeps for itself or for other jobs: its state with the
/// marks, caches and sibling snapshots, the checkouts, and the Cargo home, which
/// can hold a registry's credentials.
fn hidden_folders(config: &Config) -> io::Result<Vec<PathBuf>> {
    let mut folders = vec![config.state_root.clone(), config.state_dir()];
    folders.extend(HIDDEN.iter().map(PathBuf::from));
    folders.extend(config.workspace_roots.iter().cloned());
    folders.extend(config.owned_workspace_roots.iter().cloned());
    folders.extend(
        config
            .caller_roots
            .iter()
            .map(|root| root.host_root.clone()),
    );
    folders.extend(shared_cargo_home(config.cargo_home.as_deref()).ok());
    let mut found = BTreeSet::new();
    for folder in folders {
        match fs::canonicalize(&folder) {
            Ok(folder) if folder.parent().is_some() && folder.is_dir() => {
                found.insert(folder);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("hide {} from package managers: {error}", folder.display()),
                ))
            }
        }
    }
    Ok(found.into_iter().collect())
}

/// Which file a tool's version was read from. An update replaces the file.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ToolFile {
    path: PathBuf,
    device: u64,
    inode: u64,
    size: u64,
    changed: (i64, i64),
}

/// The answers so far. Each costs a unit, and a checkout can hold many projects.
static VERSIONS: Mutex<BTreeMap<ToolFile, Vec<u8>>> = Mutex::new(BTreeMap::new());

/// What `executable` prints for `--version`. It runs behind the same walls as an
/// install and in an empty folder: in the checkout, `.npmrc` would be read, and
/// pnpm would fetch and start another version that the project names.
fn confined_version(
    config: &Config,
    account: Account,
    tools: &JavascriptTools,
    executable: &Path,
) -> io::Result<Vec<u8>> {
    let metadata = fs::metadata(executable).map_err(javascript_install_failure)?;
    let file = ToolFile {
        path: executable.to_path_buf(),
        device: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.size(),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    };
    if let Some(version) = VERSIONS.lock().unwrap().get(&file) {
        return Ok(version.clone());
    }
    // The unit's /tmp is its own and starts empty.
    let mut command = Command::new(executable);
    command
        .arg("--version")
        .current_dir("/tmp")
        .env("PATH", tools.search_path())
        .env("HOME", "/tmp");
    let version = helper::output(
        config,
        Helper::JavascriptVersion,
        Helper::JavascriptVersion.limit(config),
        &command,
        &View::default().confined(confinement(config, account)?),
    )?;
    VERSIONS.lock().unwrap().insert(file, version.clone());
    Ok(version)
}

fn confined_install(
    config: &Config,
    account: Account,
    tree: JobTree<'_>,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
    command: &mut Command,
    cache: &Path,
) -> io::Result<()> {
    let checkout = tree.host.as_path();
    let root = owner::directory(checkout)?;
    let mut directories: BTreeSet<PathBuf> = javascript_participants(checkout, tracked, install)?
        .iter()
        .map(|manifest| manifest.parent().unwrap_or(Path::new("")).to_path_buf())
        .collect();
    directories.extend(javascript_inputs::unread_members(tracked, install));
    directories.extend(javascript_inputs::npm_folders(checkout, tracked, install));
    let mut folders = Vec::new();
    let view = (|| -> io::Result<View> {
        for directory in &directories {
            if word(&tree.caller.join(directory)).is_err() {
                return Err(io::Error::other(format!(
                    "Motor can't install packages in the folder {directory:?}, because its path \
                     isn't UTF-8 or has a quote, a colon, a backslash or a control character"
                )));
            }
        }
        let_others_read(&root, tracked)?;
        let store = cache.join(STORE);
        let mut view = View::default()
            .read_only(checkout, tree.caller)
            .read_write(&store, &store)
            .confined(confinement(config, account)?);
        for directory in directories.iter().cloned() {
            folders.push(ModulesFolder::open(&root, directory, tracked, install)?);
        }
        for folder in &folders {
            folder.hand_over(account)?;
            let modules = folder.directory.join("node_modules");
            view = view.read_write(&checkout.join(&modules), &tree.caller.join(&modules));
        }
        if javascript_manager(install.lockfile) != "bun" {
            let script = cache.join(CHMOD_SCRIPT_NAME);
            fs::write(&script, CHMOD_SCRIPT)?;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o644))?;
            view = view.read_only(&script, &script);
            command.env("NODE_OPTIONS", node_options(&script)?);
        }
        Ok(view)
    })();
    let started = view.is_ok();
    // As "other", because "not found" would be reported as a missing manager.
    let failed = |error: io::Error| javascript_install_failure(io::Error::other(error));
    let unstarted = |error: io::Error| unstarted_install_failure(io::Error::other(error));
    let result = view.map_err(unstarted).and_then(|view| {
        helper::run(
            config,
            Helper::JavascriptInstall,
            Helper::JavascriptInstall.limit(config),
            command,
            &view,
        )
        .map_err(|error| {
            if UnsettledHelper::is(&error) || crate::setup_control::check().is_err() {
                error
            } else {
                // Also if the unit couldn't start: the job can do without packages.
                failed(error)
            }
        })
    });
    if matches!(&result, Err(error) if UnsettledHelper::is(error)) {
        // The manager may still be running, so its files aren't settled either.
        // This refuses the job, and the next preparation starts by removing them.
        return result;
    }
    let mut finished = Ok(());
    for folder in folders {
        let taken = folder.take_back(started, result.is_ok());
        // A failure that must refuse the job outranks one that only warns.
        if let Err(error) = taken {
            let outranks = match &finished {
                Ok(()) => true,
                Err(earlier) => {
                    is_javascript_install_failure(earlier) && !is_javascript_install_failure(&error)
                }
            };
            if outranks {
                finished = Err(error);
            }
        }
    }
    match (result, finished) {
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(finished)) if is_javascript_install_failure(&finished) => Err(error),
        (_, finished) => finished,
    }
}

/// Loads the script in every Node process of the unit, after the options that
/// the runner's own environment sets.
fn node_options(script: &Path) -> io::Result<OsString> {
    // The same spellings a bind of the script would refuse.
    let script = script
        .to_str()
        .filter(|script| !script.contains(['"', '\\']))
        .ok_or_else(|| io::Error::other("the package cache has an unusual path"))?;
    let mut options = std::env::var_os("NODE_OPTIONS").unwrap_or_default();
    if !options.is_empty() {
        options.push(" ");
    }
    options.push(format!("--require \"{script}\""));
    Ok(options)
}

/// The `node_modules` of one folder that takes part in an install.
struct ModulesFolder {
    /// The folder with the manifest, relative to the checkout.
    directory: PathBuf,
    /// The only descriptor that is held for a folder, as there can be thousands.
    /// Only the runner may change the names in it.
    parent: File,
    /// The runner made it for this install, so it's removed if it stays empty.
    created: bool,
    /// It holds files of the repository, which nobody could restore.
    tracked: bool,
    /// It belongs to an enclosing workspace. The clean-up after a failed install
    /// covers only the project itself and what is below it.
    enclosing: bool,
}

impl ModulesFolder {
    fn open(
        root: &File,
        directory: PathBuf,
        tracked: &JavascriptTree,
        install: &JavascriptInstall,
    ) -> io::Result<Self> {
        let named = |error: io::Error| {
            io::Error::other(format!(
                "prepare {}: {error}",
                directory.join("node_modules").display()
            ))
        };
        let parent = owner::directory_at(root, &directory).map_err(named)?;
        let created = make_directory(&parent, MODULES, 0o755).map_err(named)?;
        Ok(Self {
            created,
            tracked: tracked
                .tracked_node_modules
                .contains(&directory.join("node_modules")),
            enclosing: !directory.starts_with(&install.directory),
            parent,
            directory,
        })
    }

    /// Gives the folder and all in it to `account`. A link in its place is
    /// refused.
    fn give_to(&self, account: Account) -> io::Result<()> {
        let modules = open_at(&self.parent, MODULES, libc::O_RDONLY | libc::O_DIRECTORY)?;
        own_tree(&modules, account)
    }

    fn hand_over(&self, account: Account) -> io::Result<()> {
        self.give_to(account)
            .map_err(|error| self.named("hand over", &error))
    }

    /// Makes the folder and all in it the runner's again, or removes it.
    /// `started` says whether the manager may have run, `installed` whether it
    /// succeeded.
    fn take_back(&self, started: bool, installed: bool) -> io::Result<()> {
        if self.created {
            match unlink(&self.parent, MODULES, libc::AT_REMOVEDIR) {
                Ok(()) => return Ok(()),
                Err(error) if error.raw_os_error() == Some(libc::ENOTEMPTY) => {}
                Err(error) => return Err(self.named("remove", &error)),
            }
            if self.enclosing && !installed {
                return remove_tree(&self.parent, MODULES)
                    .map_err(|error| self.named("remove", &error));
            }
        }
        let Err(error) = self.give_to(Account::runner()) else {
            return Ok(());
        };
        let error = self.named("take back", &error);
        if !started {
            // Whatever stands in the way was there before. The hand-over left the
            // same files alone, so nothing has changed.
            return Err(unstarted_install_failure(error));
        }
        if self.tracked {
            return Err(error);
        }
        if self.enclosing {
            remove_tree(&self.parent, MODULES).map_err(|error| self.named("remove", &error))?;
        }
        Err(javascript_install_failure(error))
    }

    fn named(&self, step: &str, error: &io::Error) -> io::Error {
        io::Error::other(format!(
            "{step} {}: {error}",
            self.directory.join("node_modules").display()
        ))
    }
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    Ok(CString::new(name.as_bytes())?)
}

fn succeeded(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Opens the entry `name` of `parent` itself, never what a link leads to.
fn open_at(parent: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: the name ends in NUL, and a new descriptor belongs to the File.
    unsafe {
        let fd = libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_fd(fd))
    }
}

/// Makes the folder `name` in `parent` and says whether it's new.
fn make_directory(parent: &File, name: &CStr, mode: libc::mode_t) -> io::Result<bool> {
    // SAFETY: the name ends in NUL.
    match succeeded(unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), mode) }) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

fn make_folder(parent: &File, name: &CStr, mode: libc::mode_t) -> io::Result<File> {
    make_directory(parent, name, mode)?;
    open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY)
}

fn unlink(parent: &File, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: the name ends in NUL.
    succeeded(unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) })
}

/// Changes the owner of the entry `name` of `parent`, which can be a link
/// itself, or of `parent` for an empty name.
fn change_owner(parent: &File, name: &CStr, account: Account) -> io::Result<()> {
    // SAFETY: the name ends in NUL.
    succeeded(unsafe {
        libc::fchownat(
            parent.as_raw_fd(),
            name.as_ptr(),
            account.uid,
            account.gid,
            libc::AT_SYMLINK_NOFOLLOW | libc::AT_EMPTY_PATH,
        )
    })
}

/// A path that leads to the file behind an open descriptor, whatever has become
/// of its name.
fn descriptor_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// Reads the entries of an open folder one after the other, as there can be too
/// many of them to keep in memory.
fn entries(folder: &File) -> io::Result<fs::ReadDir> {
    fs::read_dir(descriptor_path(folder))
}

/// Gives `tree` and everything in it to `account`, without following a link and
/// without leaving the file system.
///
/// A file with a second name is refused: the other name can be anywhere on the
/// disk, and the file would change its owner there too. So are pipes, sockets
/// and devices, which would hang or mislead whoever opens them later. The walk
/// goes on after such a file, so that as much as possible has the right owner,
/// and returns the first problem.
fn own_tree(tree: &File, account: Account) -> io::Result<()> {
    struct Level {
        folder: File,
        entries: fs::ReadDir,
        path: PathBuf,
    }
    let device = tree.metadata()?.dev();
    let mut problem = None;
    let mut refuse = |path: &Path, reason: &str| {
        problem.get_or_insert_with(|| io::Error::other(format!("{} {reason}", path.display())));
    };
    own_entry(tree, &tree.metadata()?, account)?;
    let mut levels = vec![Level {
        entries: entries(tree)?,
        folder: tree.try_clone()?,
        path: PathBuf::new(),
    }];
    while let Some(level) = levels.last_mut() {
        // An install can leave millions of files, and a preparation that goes on
        // for a minute after its stop makes the runner accept no more jobs.
        crate::setup_control::check()?;
        let Some(name) = level.entries.next() else {
            levels.pop();
            continue;
        };
        let name = name?.file_name();
        let path = level.path.join(&name);
        let entry = open_at(&level.folder, &c_name(&name)?, libc::O_PATH)?;
        let metadata = entry.metadata()?;
        let kind = metadata.file_type();
        if metadata.dev() != device {
            refuse(&path, "is on another file system");
            continue;
        }
        if !kind.is_dir() && metadata.nlink() != 1 {
            refuse(&path, "has more than one name");
            continue;
        }
        if !kind.is_dir() && !kind.is_file() && !kind.is_symlink() {
            refuse(&path, "is neither a file, a folder nor a link");
        }
        own_entry(&entry, &metadata, account)?;
        if kind.is_dir() {
            if levels.len() >= MAX_DEPTH || path.as_os_str().len() > MAX_PATH_BYTES {
                refuse(&path, "is nested too deeply");
                continue;
            }
            let folder = open_at(&entry, c".", libc::O_RDONLY | libc::O_DIRECTORY)?;
            levels.push(Level {
                entries: entries(&folder)?,
                folder,
                path,
            });
        }
    }
    problem.map_or(Ok(()), Err)
}

/// Gives one entry to `account`. A plain file or folder also loses the bits that
/// make it run as its owner, and its owner may always read and change it.
fn own_entry(entry: &File, metadata: &fs::Metadata, account: Account) -> io::Result<()> {
    if (metadata.uid(), metadata.gid()) != (account.uid, account.gid) {
        change_owner(entry, c"", account)?;
    }
    if metadata.is_file() || metadata.is_dir() {
        let mode = metadata.mode() & 0o7777;
        let mut wanted = (mode & 0o777) | 0o600;
        if metadata.is_dir() || mode & 0o111 != 0 {
            wanted |= 0o100;
        }
        if wanted != mode {
            fs::set_permissions(descriptor_path(entry), fs::Permissions::from_mode(wanted))?;
        }
    }
    Ok(())
}

/// Lets every account read the tracked files and folders of a checkout. Git
/// creates them so, but an earlier job in the same checkout can have changed
/// that, and `motor-setup` is in no group that would help it.
fn let_others_read(root: &File, tracked: &JavascriptTree) -> io::Result<()> {
    // The files of one folder follow each other, except for its subfolders'.
    let mut last: Option<(PathBuf, File)> = None;
    for (path, object) in &tracked.objects {
        crate::setup_control::check()?;
        let others = match (object.kind.as_str(), object.mode.as_str()) {
            ("tree", _) => 0o005,
            ("blob", "100755") => 0o005,
            ("blob", "100644") => 0o004,
            _ => continue,
        };
        let entry = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => {
                if last.as_ref().is_none_or(|(last, _)| last != parent) {
                    last = match owner::directory_at(root, parent) {
                        Ok(folder) => Some((parent.to_path_buf(), folder)),
                        // A job can have put something else there. What of it
                        // matters to the install has been checked before.
                        Err(_) => continue,
                    };
                }
                let folder = &last.as_ref().expect("the folder was just opened").1;
                match open_at(folder, &c_name(name)?, libc::O_PATH) {
                    Ok(entry) => entry,
                    Err(_) => continue,
                }
            }
            _ => root.try_clone()?,
        };
        let metadata = entry.metadata()?;
        let expected = if object.kind == "tree" {
            metadata.is_dir()
        } else {
            metadata.is_file()
        };
        let mode = metadata.mode() & 0o7777;
        if expected && mode & others != others {
            fs::set_permissions(
                descriptor_path(&entry),
                fs::Permissions::from_mode(mode | others),
            )?;
        }
    }
    Ok(())
}

/// The folder of the runner's state that holds the package caches.
pub(crate) const CACHES: &str = "js-manager-caches";

/// The start of a package cache's name while it waits in the trash.
pub(crate) const TRASHED_CACHE: &str = "package-store-";

/// Whether `path` is a package cache of the runner with the state folder `state`,
/// at its place or in the trash. A package manager filled its store and can have
/// nested folders in it so deep that no path reaches them. So it must only be
/// removed with [`remove_store`], and nothing may walk through it by paths.
pub(crate) fn is_package_cache(state: &Path, path: &Path) -> bool {
    let trashed = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(TRASHED_CACHE));
    path.parent() == Some(state.join(CACHES).as_path())
        || trashed && path.parent() == Some(state.join("trash").as_path())
}

/// Removes a package cache: the store and the file that names its repository.
pub(crate) fn remove_store(cache: &Path) -> io::Result<()> {
    let (Some(parent), Some(name)) = (cache.parent(), cache.file_name()) else {
        return Err(io::Error::other("a package store needs a parent folder"));
    };
    remove_tree(&owner::directory(parent)?, &c_name(name)?)
}

/// Removes the folder `name` of `parent` with everything in it, or a link or
/// file of that name. No depth of nesting can exhaust the runner's descriptors
/// or stack, which would let a repository stop it: each folder's subfolders are
/// moved up into the tree's own top folder before it goes. If the preparation is
/// stopped, the rest stays for the next one.
pub(super) fn remove_tree(parent: &File, name: &CStr) -> io::Result<()> {
    let directory = libc::O_RDONLY | libc::O_DIRECTORY;
    let root = match open_at(parent, name, directory) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) => {
            return unlink(parent, name, 0)
        }
        Err(error) => return Err(error),
    };
    // Nobody could have guessed these names and made one already.
    let prefix = Uuid::now_v7();
    let mut moved = 0u64;
    loop {
        // Entries that are removed or added while a folder is read can be left
        // out, so it's read again until a pass finds nothing.
        let (mut found, mut removed) = (false, false);
        for entry in entries(&root)? {
            crate::setup_control::check()?;
            found = true;
            let name = c_name(&entry?.file_name())?;
            if remove_unless_full(&root, &name)? {
                removed = true;
                continue;
            }
            let folder = open_at(&root, &name, directory)?;
            for inner in entries(&folder)? {
                crate::setup_control::check()?;
                let inner = c_name(&inner?.file_name())?;
                if !remove_unless_full(&folder, &inner)? {
                    moved += 1;
                    let target = CString::new(format!(".{prefix}-{moved}"))?;
                    // SAFETY: both names end in NUL.
                    succeeded(unsafe {
                        libc::renameat(
                            folder.as_raw_fd(),
                            inner.as_ptr(),
                            root.as_raw_fd(),
                            target.as_ptr(),
                        )
                    })?;
                }
                removed = true;
            }
        }
        if !found {
            return unlink(parent, name, libc::AT_REMOVEDIR);
        }
        if !removed {
            return Err(io::Error::from_raw_os_error(libc::ENOTEMPTY));
        }
    }
}

/// Removes the entry `name` of `parent`, and says whether that was possible. It
/// isn't for a folder with something in it.
fn remove_unless_full(parent: &File, name: &CStr) -> io::Result<bool> {
    match unlink(parent, name, 0) {
        Ok(()) => return Ok(true),
        // It's a folder.
        Err(error) if matches!(error.raw_os_error(), Some(libc::EISDIR | libc::EPERM)) => {}
        Err(error) => return Err(error),
    }
    match unlink(parent, name, libc::AT_REMOVEDIR) {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == Some(libc::ENOTEMPTY) => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "javascript_install_tests.rs"]
mod tests;
