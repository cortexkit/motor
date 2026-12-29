//! Fixed-origin transport. Neither URLs nor transport errors escape this module.

mod budget;
#[cfg(test)]
mod tests;

use std::{
    io::{Read, Write},
    time::Duration,
};

use reqwest::{blocking, header, redirect, StatusCode, Url};

use super::{
    planner::{Request, RequestKind, MAX_MOD_BYTES},
    verify::MAX_ZIP_BYTES,
    Control, InputError,
};
pub(super) use budget::{Budget, MAX_DOWNLOADED};

const MAX_WAIT: Duration = Duration::from_secs(5);
const BUFFER: usize = 32 * 1024;
const PROXY: &str = "https://proxy.golang.org";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Problem {
    Transport,
    Status,
    Redirect,
    FileLimit,
    DownloadLimit,
    ExpandedLimit,
    StepLimit,
    TransportCutoff,
    Structure,
    Digest,
    Read,
    Stopped,
    Staging,
    Internal,
}

pub(super) trait Transport: Sync {
    fn for_wait(&self, _wait: Duration) -> Result<Option<Self>, Problem>
    where
        Self: Sized,
    {
        Ok(None)
    }

    fn get(&self, url: Url, wait: Duration) -> Result<impl Response, Problem>;
}

pub(super) trait Response: Read {
    fn status(&self) -> StatusCode;
    fn location(&self) -> Option<&str>;
    fn content_length(&self) -> Option<u64>;
}

pub(super) struct Http(blocking::Client);

impl Http {
    pub(super) fn new() -> Result<Self, Problem> {
        Self::with_wait(MAX_WAIT)
    }

    fn with_wait(wait: Duration) -> Result<Self, Problem> {
        // The blocking client timeout bounds each wait. Setting a request
        // timeout instead would impose a second, total timeout on the body.
        crate::http_client_builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(wait)
            .timeout(wait)
            .build()
            .map(Self)
            .map_err(|_| Problem::Transport)
    }
}

impl Transport for Http {
    fn for_wait(&self, wait: Duration) -> Result<Option<Self>, Problem> {
        if wait == MAX_WAIT {
            Ok(None)
        } else {
            Self::with_wait(wait).map(Some)
        }
    }

    fn get(&self, url: Url, _wait: Duration) -> Result<impl Response, Problem> {
        self.0.get(url).send().map_err(|_| Problem::Transport)
    }
}

impl Response for blocking::Response {
    fn status(&self) -> StatusCode {
        self.status()
    }

    fn location(&self) -> Option<&str> {
        let mut values = self.headers().get_all(header::LOCATION).iter();
        let value = values.next()?.to_str().ok()?;
        values.next().is_none().then_some(value)
    }

    fn content_length(&self) -> Option<u64> {
        self.content_length()
    }
}

pub(super) fn check(control: &Control<'_>) -> Result<Duration, Problem> {
    match control.check() {
        Ok(()) => {
            let remaining = control.deadline.saturating_duration_since(control.now());
            if remaining.is_zero() {
                control.check_setup().map_err(|_| Problem::Stopped)?;
                return Err(Problem::StepLimit);
            }
            Ok(remaining)
        }
        Err(InputError::StepLimit) => Err(Problem::StepLimit),
        Err(_) => Err(Problem::Stopped),
    }
}

pub(super) fn fetch(
    transport: &impl Transport,
    control: &Control<'_>,
    budget: &Budget,
    request: &Request,
    output: &mut impl Write,
) -> Result<(), Problem> {
    let (extension, limit) = match request.kind {
        RequestKind::Mod => ("mod", MAX_MOD_BYTES as u64),
        RequestKind::Zip => ("zip", MAX_ZIP_BYTES),
        RequestKind::ReplayMod => return Err(Problem::Internal),
    };
    let mut url = Url::parse(&format!(
        "{PROXY}/{}/@v/{}.{extension}",
        request.escaped.path, request.escaped.version
    ))
    .map_err(|_| Problem::Internal)?;
    let result = (|| {
        for redirected in [false, true] {
            // Leave time for a full body read even if waiting for headers
            // consumes the entire granted wait.
            let wait = (check(control)? / 2).min(MAX_WAIT);
            if wait.is_zero() {
                return Err(Problem::StepLimit);
            }
            budget.check_start()?;
            let prepared = transport.for_wait(wait);
            // Building a blocking client waits for its runtime thread to start.
            // Recheck the deadline before sending with the captured wait.
            if check(control)? < wait {
                return Err(Problem::StepLimit);
            }
            budget.check_start()?;
            let prepared = prepared?;
            let response = prepared
                .as_ref()
                .unwrap_or(transport)
                .get(url.clone(), wait);
            check(control)?;
            let response = response?;
            let status = response.status();
            if status == StatusCode::OK {
                return copy(control, budget, response, wait, limit, output);
            }
            if !status.is_redirection() {
                return Err(Problem::Status);
            }
            if redirected
                || request.kind != RequestKind::Zip
                || !matches!(
                    status,
                    StatusCode::MOVED_PERMANENTLY
                        | StatusCode::FOUND
                        | StatusCode::SEE_OTHER
                        | StatusCode::TEMPORARY_REDIRECT
                        | StatusCode::PERMANENT_REDIRECT
                )
            {
                return Err(Problem::Redirect);
            }
            url = response
                .location()
                .and_then(storage_redirect)
                .ok_or(Problem::Redirect)?;
        }
        Err(Problem::Internal)
    })();
    budget.finish_transfer(result);
    result
}

fn storage_redirect(location: &str) -> Option<Url> {
    // URL parsing normalizes whitespace, slashes, ports and empty userinfo.
    // Check the authority spelling as well as the parsed origin.
    let tail = location.strip_prefix("https://")?;
    let (authority, _) = tail.split_once('/')?;
    if !(authority.eq_ignore_ascii_case("storage.googleapis.com")
        || authority.eq_ignore_ascii_case("storage.googleapis.com:443"))
        || location
            .bytes()
            .any(|byte| byte.is_ascii_control() || matches!(byte, b' ' | b'\\'))
    {
        return None;
    }
    let url = Url::parse(location).ok()?;
    if url.host_str() != Some("storage.googleapis.com")
        || url.port().is_some()
        || url.fragment().is_some()
        || url
            .path()
            .strip_prefix("/proxy-golang-org-prod/")?
            .is_empty()
    {
        return None;
    }
    let (mut access, mut expires, mut signature) = (false, false, false);
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "GoogleAccessId" if !access && !value.is_empty() => access = true,
            "Expires"
                if !expires && !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) =>
            {
                expires = true
            }
            "Signature" if !signature && !value.is_empty() => signature = true,
            _ => return None,
        }
    }
    (access && expires && signature).then_some(url)
}

fn copy(
    control: &Control<'_>,
    budget: &Budget,
    mut response: impl Response,
    wait: Duration,
    mut remaining: u64,
    output: &mut impl Write,
) -> Result<(), Problem> {
    if response.content_length().is_some_and(|len| len > remaining) {
        return Err(Problem::FileLimit);
    }
    let mut buffer = [0; BUFFER];
    loop {
        let want = remaining.clamp(1, BUFFER as u64) as usize;
        let count = budget.read(control, &mut buffer[..want], |buffer| {
            // The response uses the same blocking wait throughout. Do not
            // start a read if that whole wait no longer fits.
            if check(control)? < wait {
                return Err(Problem::StepLimit);
            }
            response.read(buffer).map_err(|_| Problem::Transport)
        });
        // Account for bytes delivered by the read even if we must discard
        // them because the operation was stopped while blocked.
        check(control)?;
        let count = count?;
        if count == 0 {
            return Ok(());
        }
        remaining = remaining
            .checked_sub(count as u64)
            .ok_or(Problem::FileLimit)?;
        output
            .write_all(&buffer[..count])
            .map_err(|_| Problem::Staging)?;
    }
}
