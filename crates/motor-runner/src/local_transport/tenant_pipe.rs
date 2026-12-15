use super::{native::pipe_with_descriptor, tenant_pipe_descriptor};
use std::{
    io,
    mem::{offset_of, size_of},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::PathBuf,
    ptr::null_mut,
};
use tokio::{net::windows::named_pipe::NamedPipeServer, sync::Mutex};
use windows_sys::Win32::{
    Foundation::{LocalFree, ERROR_INSUFFICIENT_BUFFER, HANDLE},
    Security::{
        Authorization::ConvertStringSidToSidW, EqualSid, GetTokenInformation, TokenGroups,
        TokenUser, PSID, SID_AND_ATTRIBUTES, TOKEN_GROUPS, TOKEN_QUERY, TOKEN_USER,
    },
    System::{
        Pipes::GetNamedPipeClientProcessId,
        Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
    },
};

// TOKEN_GROUPS attribute bits from winnt.h.
const SE_GROUP_ENABLED: u32 = 0x0000_0004;
const SE_GROUP_USE_FOR_DENY_ONLY: u32 = 0x0000_0010;

/// Local tenant listener that yields only clients whose process token carries
/// the configured service SID: as the token user (a service running as its
/// virtual account, `NT SERVICE\<name>`) or as an enabled group (a service
/// running as another account with an unrestricted service SID).
pub struct TenantPipe {
    name: PathBuf,
    sid: String,
    descriptor: String,
    next: Mutex<NamedPipeServer>,
}

impl TenantPipe {
    pub fn bind(name: PathBuf, sid: &str) -> io::Result<Self> {
        let descriptor = tenant_pipe_descriptor(sid)?;
        let next = Mutex::new(pipe_with_descriptor(&name, &descriptor, true)?);
        Ok(Self {
            name,
            sid: sid.into(),
            descriptor,
            next,
        })
    }

    pub async fn accept(&self) -> io::Result<NamedPipeServer> {
        let mut next = self.next.lock().await;
        loop {
            next.connect().await?;
            let replacement = pipe_with_descriptor(&self.name, &self.descriptor, false)?;
            let connected = std::mem::replace(&mut *next, replacement);
            match client_has_service_sid(&connected, &self.sid) {
                Ok(true) => return Ok(connected),
                Ok(false) => {
                    tracing::warn!("local VM tenant connection refused: service SID not enabled")
                }
                Err(error) => {
                    tracing::warn!(%error, "local VM tenant connection refused: cannot verify client token")
                }
            }
        }
    }
}

struct LocalSid(PSID);
impl Drop for LocalSid {
    fn drop(&mut self) {
        // The converter allocates this SID with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

fn client_has_service_sid(pipe: &NamedPipeServer, sid: &str) -> io::Result<bool> {
    let mut pid = 0;
    if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        return Err(io::Error::other("named pipe client has no process ID"));
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let mut token: HANDLE = null_mut();
    if unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let encoded_sid: Vec<_> = sid.encode_utf16().chain(Some(0)).collect();
    let mut expected = null_mut();
    if unsafe { ConvertStringSidToSidW(encoded_sid.as_ptr(), &mut expected) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let expected = LocalSid(expected);
    Ok(token_user_is(&token, &expected)? || token_has_group(&token, &expected)?)
}

fn token_user_is(token: &OwnedHandle, sid: &LocalSid) -> io::Result<bool> {
    let mut required = 0;
    let token = token.as_raw_handle();
    if unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut required) } != 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
        || (required as usize) < size_of::<TOKEN_USER>()
    {
        return Err(io::Error::other("cannot size client token user"));
    }
    // TOKEN_USER is followed by the SID it points to, so keep pointer alignment.
    let mut buffer = vec![0usize; (required as usize).div_ceil(size_of::<usize>())];
    let mut written = 0;
    let user = buffer.as_mut_ptr();
    if unsafe { GetTokenInformation(token, TokenUser, user.cast(), required, &mut written) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if (written as usize) < size_of::<TOKEN_USER>() {
        return Err(io::Error::other("invalid client token user length"));
    }
    let user = unsafe { user.cast::<TOKEN_USER>().read() };
    Ok(unsafe { EqualSid(user.User.Sid, sid.0) } != 0)
}

fn token_has_group(token: &OwnedHandle, sid: &LocalSid) -> io::Result<bool> {
    let mut required = 0;
    let token = token.as_raw_handle();
    if unsafe { GetTokenInformation(token, TokenGroups, null_mut(), 0, &mut required) } != 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
        || required < offset_of!(TOKEN_GROUPS, Groups) as u32
    {
        return Err(io::Error::other("cannot size client token groups"));
    }
    // TOKEN_GROUPS contains a variable-length, pointer-aligned array.
    let mut buffer = vec![0usize; (required as usize).div_ceil(size_of::<usize>())];
    let mut written = 0;
    let groups = buffer.as_mut_ptr();
    if unsafe { GetTokenInformation(token, TokenGroups, groups.cast(), required, &mut written) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    let offset = offset_of!(TOKEN_GROUPS, Groups);
    if written > required || (written as usize) < offset {
        return Err(io::Error::other("invalid client token groups length"));
    }
    let count = unsafe { groups.cast::<u32>().read() } as usize;
    if count > (written as usize - offset) / size_of::<SID_AND_ATTRIBUTES>() {
        return Err(io::Error::other("invalid client token group count"));
    }
    let entries = unsafe {
        std::slice::from_raw_parts(groups.byte_add(offset).cast::<SID_AND_ATTRIBUTES>(), count)
    };
    Ok(entries.iter().any(|entry| {
        entry.Attributes & (SE_GROUP_ENABLED | SE_GROUP_USE_FOR_DENY_ONLY) == SE_GROUP_ENABLED
            && unsafe { EqualSid(entry.Sid, sid.0) } != 0
    }))
}
