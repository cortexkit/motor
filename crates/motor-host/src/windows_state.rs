//! Validates the local, operator-provisioned tree that holds Windows host state.
use anyhow::{ensure, Context, Result};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{LocalFree, ERROR_INSUFFICIENT_BUFFER},
    Security::{
        Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT},
        EqualSid, GetAce, GetSecurityDescriptorControl, IsValidSid, LookupAccountNameW,
        ACCESS_ALLOWED_ACE, ACL, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION,
        INHERIT_ONLY_ACE, NO_PROPAGATE_INHERIT_ACE, OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    },
    Storage::FileSystem::{
        GetDriveTypeW, GetVolumeInformationByHandleW, MoveFileExW, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
        FILE_SHARE_READ, FILE_SHARE_WRITE, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        READ_CONTROL,
    },
    System::SystemServices::ACCESS_ALLOWED_ACE_TYPE,
};

const DRIVE_FIXED: u32 = 3;

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

struct LocalAllocation(*mut std::ffi::c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: this pointer is null or is a live LocalAlloc result owned here.
        unsafe { LocalFree(self.0) };
    }
}

fn literal_sid(text: &str) -> Result<LocalAllocation> {
    let text = wide(OsStr::new(text));
    let mut sid = null_mut();
    // SAFETY: text is NUL terminated and sid points to a writable result slot.
    ensure!(
        unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut sid) } != 0,
        "invalid well-known SID"
    );
    Ok(LocalAllocation(sid))
}

fn motor_host_sid() -> Result<Vec<u32>> {
    let name = wide(OsStr::new(r"NT SERVICE\MotorHost"));
    let (mut bytes, mut chars, mut kind) = (0, 0, 0);
    // SAFETY: null buffers ask LookupAccountNameW for the necessary sizes.
    unsafe {
        LookupAccountNameW(
            null(),
            name.as_ptr(),
            null_mut(),
            &mut bytes,
            null_mut(),
            &mut chars,
            &mut kind,
        )
    };
    let error = io::Error::last_os_error();
    ensure!(
        error.raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER as i32),
        "cannot resolve MotorHost service SID: {error}"
    );
    let mut sid = vec![0u32; (bytes as usize).div_ceil(4)];
    let mut domain = vec![0u16; chars as usize];
    // SAFETY: both buffers have the byte/character capacities passed to Win32.
    if unsafe {
        LookupAccountNameW(
            null(),
            name.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut bytes,
            domain.as_mut_ptr(),
            &mut chars,
            &mut kind,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("resolve MotorHost service SID");
    }
    Ok(sid)
}

struct Allowed {
    system: LocalAllocation,
    admins: LocalAllocation,
    host: Vec<u32>,
}

impl Allowed {
    fn load() -> Result<Self> {
        Ok(Self {
            system: literal_sid("S-1-5-18")?,
            admins: literal_sid("S-1-5-32-544")?,
            host: motor_host_sid()?,
        })
    }

    fn index(&self, sid: PSID) -> Option<usize> {
        let host = self.host.as_ptr().cast_mut().cast();
        // SAFETY: the owner/ACE SID points into a live security descriptor; the
        // three reference SIDs remain alive and aligned throughout the call.
        unsafe {
            if sid.is_null() || IsValidSid(sid) == 0 {
                return None;
            }
            [self.system.0, self.admins.0, host]
                .into_iter()
                .position(|allowed| EqualSid(sid, allowed) != 0)
        }
    }
}

fn validate_acl(file: &File, allowed: &Allowed, directory: bool, root: bool) -> Result<()> {
    let mut owner = null_mut();
    let mut dacl: *mut ACL = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: the file handle is live and all output slots are writable. The
    // owner and DACL point into the returned allocation, freed at scope exit.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    let _descriptor = LocalAllocation(descriptor);
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32)).context("read host state DACL");
    }
    ensure!(
        allowed.index(owner).is_some() && !dacl.is_null(),
        "host state must have a trusted owner and a non-null DACL"
    );
    if root {
        let (mut control, mut revision) = (0, 0);
        // SAFETY: descriptor is the successful GetSecurityInfo result.
        ensure!(
            unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } != 0
                && control & SE_DACL_PROTECTED != 0,
            "host state root must block ACL inheritance from its parent"
        );
    }
    let mut inheritable = [false; 3];
    // SAFETY: dacl is a non-null ACL returned by GetSecurityInfo.
    for index in 0..unsafe { (*dacl).AceCount } as u32 {
        let mut ace: *mut std::ffi::c_void = null_mut();
        // SAFETY: the index is bounded by the ACL count and ace is writable.
        ensure!(
            unsafe { GetAce(dacl, index, &mut ace) } != 0,
            "invalid host state ACE"
        );
        // SAFETY: inspect the ACE header first; only cast allow ACEs to their full layout.
        let header = unsafe { &*ace.cast::<windows_sys::Win32::Security::ACE_HEADER>() };
        ensure!(
            header.AceType as u32 == ACCESS_ALLOWED_ACE_TYPE,
            "host state DACL must contain only allow ACEs"
        );
        let sid =
            unsafe { std::ptr::addr_of_mut!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart) }.cast();
        let principal = allowed.index(sid).context(
            "host state DACL grants access outside SYSTEM, Administrators and MotorHost",
        )?;
        let flags = header.AceFlags as u32;
        if flags
            & (OBJECT_INHERIT_ACE
                | CONTAINER_INHERIT_ACE
                | INHERIT_ONLY_ACE
                | NO_PROPAGATE_INHERIT_ACE)
            == OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        {
            inheritable[principal] = true;
        }
    }
    // The store may narrow its own subdirectories to the service account.
    // Only the operator-provisioned root must grant all three principals.
    ensure!(
        if root {
            inheritable.into_iter().all(|applies| applies)
        } else {
            !directory || inheritable.into_iter().any(|applies| applies)
        },
        "host state directory lacks trusted inheritable access for its children"
    );
    Ok(())
}

fn validate_absolute(path: &Path) -> Result<()> {
    let mut parts = path.components();
    ensure!(
        matches!(parts.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
            && parts.next() == Some(Component::RootDir)
            && parts.all(|part| matches!(part, Component::Normal(name)
                if !name.encode_wide().any(|c| matches!(c, 0 | 58))
                    && !matches!(name.encode_wide().last(), Some(32 | 46)))),
        "host state paths must be absolute local drive paths without parent components or alternate streams"
    );
    Ok(())
}

fn open_no_reparse(path: &Path, access: u32) -> Result<File> {
    let file = OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .with_context(|| format!("open host state path {}", path.display()))?;
    ensure!(
        file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "host state path is a reparse point: {}",
        path.display()
    );
    Ok(file)
}

fn validate_tree(directory: &Path, allowed: &Allowed) -> Result<()> {
    let mut directories = vec![directory.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            let file = open_no_reparse(&path, READ_CONTROL)?;
            let metadata = file.metadata()?;
            validate_acl(&file, allowed, metadata.is_dir(), false)
                .with_context(|| format!("validate {}", path.display()))?;
            if metadata.is_dir() {
                directories.push(path);
            } else {
                ensure!(
                    metadata.is_file(),
                    "host state entry is not a regular file: {}",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

pub struct Tree {
    root: PathBuf,
    // Keep every ancestor pinned against deletion or rename until the host
    // stops using name-based APIs (including SQLite) under the private root.
    _directories: Vec<File>,
}

impl Tree {
    pub fn open(root: &Path) -> Result<Self> {
        validate_absolute(root)?;
        ensure!(
            root.parent().is_some(),
            "host state must not be a volume root"
        );
        let allowed = Allowed::load()?;
        let mut directories = Vec::new();
        let ancestors: Vec<_> = root.ancestors().collect();
        for (index, ancestor) in ancestors.into_iter().rev().enumerate() {
            if index == 0 {
                let drive = wide(ancestor.as_os_str());
                // SAFETY: drive points to a NUL-terminated drive root.
                ensure!(
                    unsafe { GetDriveTypeW(drive.as_ptr()) } == DRIVE_FIXED,
                    "host state needs a local fixed drive"
                );
            }
            let file = open_no_reparse(ancestor, if ancestor == root { READ_CONTROL } else { 0 })?;
            ensure!(
                file.metadata()?.is_dir(),
                "host state ancestor is not a directory"
            );
            directories.push(file);
        }
        let file = directories.last().context("missing host state directory")?;
        let mut filesystem = [0u16; 32];
        // SAFETY: the live directory handle is pinned in directories; all
        // optional result pointers but the adequately sized name buffer are null.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                file.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
                filesystem.as_mut_ptr(),
                filesystem.len() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error()).context("query host state filesystem");
        }
        ensure!(
            filesystem.starts_with(&[78, 84, 70, 83, 0]),
            "host state must be on NTFS"
        );
        validate_acl(file, &allowed, true, true).context("validate host state root")?;
        Ok(Self {
            root: root.into(),
            _directories: directories,
        })
    }

    pub fn for_config(config: &Path) -> Result<Self> {
        let tree = Self::open(
            config
                .parent()
                .context("host config needs a private parent directory")?,
        )?;
        tree.validate_file(config, true)?;
        Ok(tree)
    }

    fn validate_member(
        &self,
        path: &Path,
        directory: bool,
        required: bool,
        allowed: &Allowed,
    ) -> Result<bool> {
        validate_absolute(path)?;
        ensure!(
            path.starts_with(&self.root) && path != self.root,
            "{} must be inside the protected host state directory {}",
            path.display(),
            self.root.display()
        );
        let members: Vec<_> = path
            .ancestors()
            .take_while(|part| *part != self.root)
            .collect();
        for member in members.into_iter().rev() {
            let file = match open_no_reparse(member, READ_CONTROL) {
                Ok(file) => file,
                Err(error)
                    if member == path
                        && !required
                        && error
                            .downcast_ref::<io::Error>()
                            .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
                {
                    return Ok(false)
                }
                Err(error) => return Err(error),
            };
            let is_dir = directory || member != path;
            let metadata = file.metadata()?;
            ensure!(
                if is_dir {
                    metadata.is_dir()
                } else {
                    metadata.is_file()
                },
                "host state member has the wrong type: {}",
                member.display()
            );
            validate_acl(&file, allowed, is_dir, false)
                .with_context(|| format!("validate {}", member.display()))?;
        }
        Ok(true)
    }

    pub fn validate_file(&self, path: &Path, required: bool) -> Result<()> {
        self.validate_member(path, false, required, &Allowed::load()?)?;
        Ok(())
    }

    pub fn validate_journal(&self, path: &Path, required: bool) -> Result<()> {
        let allowed = Allowed::load()?;
        if self.validate_member(path, true, required, &allowed)? {
            validate_tree(path, &allowed)?;
        }
        Ok(())
    }
}

pub(crate) fn open_private(path: &Path) -> Result<File> {
    let file = open_no_reparse(path, FILE_GENERIC_READ)?;
    ensure!(
        file.metadata()?.is_file(),
        "host secret must be a regular file"
    );
    validate_acl(&file, &Allowed::load()?, false, false)?;
    Ok(file)
}

pub(crate) fn create_private(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?)
}

pub(crate) fn publish(source: &Path, target: &Path) -> io::Result<()> {
    let (source, target) = (wide(source.as_os_str()), wide(target.as_os_str()));
    // SAFETY: both paths are NUL-terminated and remain allocated throughout the call.
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
