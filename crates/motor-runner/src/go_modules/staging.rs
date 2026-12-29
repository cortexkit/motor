//! Owns the invisible working tree until the setup thread commits the proxy.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use super::planner::Request;

pub(super) const PROXY: &str = "go-proxy";
const STAGE: &str = ".go-proxy-staging";
const SCRATCH: &str = ".scratch";

pub(super) fn check_parent(parent: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(parent)?.is_dir() {
        return Err(unsafe_path());
    }
    absent(&parent.join(PROXY))?;
    absent(&parent.join(STAGE))
}

fn absent(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(unsafe_path()),
    }
}

fn unsafe_path() -> io::Error {
    io::Error::other("unsafe Go proxy staging")
}

pub(super) struct Stage {
    root: PathBuf,
    owned: bool,
    populated: bool,
}

impl Stage {
    pub(super) fn new(parent: &Path) -> io::Result<Self> {
        check_parent(parent)?;
        let root = parent.join(STAGE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&root)?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&root)?;
        let mut stage = Self {
            root,
            owned: true,
            populated: false,
        };
        if let Err(error) = fs::create_dir(stage.scratch()) {
            stage.discard()?;
            return Err(error);
        }
        Ok(stage)
    }

    fn scratch(&self) -> PathBuf {
        self.root.join(SCRATCH)
    }

    fn artifact(root: &Path, request: &Request, extension: &str) -> PathBuf {
        root.join(&request.escaped.path)
            .join("@v")
            .join(format!("{}.{extension}", request.escaped.version))
    }

    pub(super) fn new_zip(&self, sequence: usize) -> io::Result<(PathBuf, File)> {
        let path = self.scratch().join(sequence.to_string());
        let file = new_file(&path)?;
        Ok((path, file))
    }

    pub(super) fn replay_mod(&self, request: &Request, graph: bool) -> io::Result<File> {
        // Standalone builds can only promote an explicit dependency: its
        // metadata stays private until the matching ZIP passes verification.
        let root = if graph { &self.root } else { &self.scratch() };
        File::open(Self::artifact(root, request, "mod"))
    }

    pub(super) fn put_mod(
        &mut self,
        request: &Request,
        bytes: &[u8],
        keep_metadata: bool,
    ) -> io::Result<()> {
        let root = if keep_metadata {
            &self.root
        } else {
            &self.scratch()
        };
        let path = Self::artifact(root, request, "mod");
        fs::create_dir_all(path.parent().expect("artifact has an @v directory"))?;
        new_file(&path)?.write_all(bytes)?;
        if keep_metadata {
            self.put_info(request)?;
            self.populated = true;
        }
        Ok(())
    }

    pub(super) fn put_zip(
        &mut self,
        request: &Request,
        path: &Path,
        graph: bool,
    ) -> io::Result<()> {
        let dest = Self::artifact(&self.root, request, "zip");
        if !graph {
            fs::create_dir_all(dest.parent().expect("artifact has an @v directory"))?;
            move_new(
                &Self::artifact(&self.scratch(), request, "mod"),
                &Self::artifact(&self.root, request, "mod"),
            )?;
            self.put_info(request)?;
        }
        move_new(path, &dest)?;
        self.populated = true;
        Ok(())
    }

    fn put_info(&self, request: &Request) -> io::Result<()> {
        let json = serde_json::json!({"Version": request.pin.version});
        serde_json::to_writer(
            new_file(&Self::artifact(&self.root, request, "info"))?,
            &json,
        )?;
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        parent: &Path,
        check_setup: impl Fn() -> io::Result<()>,
    ) -> io::Result<bool> {
        check_setup()?;
        if !self.populated {
            self.discard().map_err(|_| unsafe_path())?;
            check_setup()?;
            return Ok(false);
        }
        fs::remove_dir_all(self.scratch()).map_err(|_| unsafe_path())?;
        check_setup()?;
        let proxy = parent.join(PROXY);
        move_new(&self.root, &proxy).map_err(|_| unsafe_path())?;
        self.root = proxy;
        check_setup()?;
        self.owned = false;
        Ok(true)
    }

    pub(super) fn discard(&mut self) -> io::Result<()> {
        if self.owned {
            fs::remove_dir_all(&self.root)?;
            self.owned = false;
        }
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = self.discard();
    }
}

fn new_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    // Both directories are in the setup-owned job home; no other writer can
    // create an entry between this check and the same-filesystem rename.
    absent(to)?;
    fs::rename(from, to)
}
