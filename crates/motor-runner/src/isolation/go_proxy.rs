use std::{collections::BTreeMap, io, path::Path, time::Instant};

use crate::{
    caller_path::{host, HostPath},
    go_modules, setup_control,
};

pub(crate) struct GoSnapshot<'a> {
    objects: HostPath<'a>,
    cwd: &'a Path,
    deadline: Instant,
    #[cfg(test)]
    prepare_fixture: Option<&'a PrepareFixture<'a>>,
}

#[cfg(test)]
type PrepareFixture<'a> =
    dyn Fn(HostPath<'_>, &str, &Path, HostPath<'_>) -> io::Result<go_modules::Outcome> + 'a;

impl<'a> GoSnapshot<'a> {
    pub(crate) fn new(objects: HostPath<'a>, cwd: &'a Path, deadline: Instant) -> Self {
        Self {
            objects,
            cwd,
            deadline,
            #[cfg(test)]
            prepare_fixture: None,
        }
    }

    pub(super) fn prepare(
        self,
        tree: &str,
        host_home: &Path,
        home: &Path,
        warnings: &mut Vec<String>,
    ) -> io::Result<String> {
        // Compute the job-side URL first so a malformed path cannot leave a
        // published proxy behind on setup failure.
        let proxy = file_proxy_url(home)?;
        let outcome = crate::setup_log::phase("prepare Go dependencies", || {
            let stop = setup_control::stop_check();
            let control = go_modules::Control::new(&stop, self.deadline);
            #[cfg(test)]
            if let Some(prepare) = self.prepare_fixture {
                return prepare(self.objects, tree, self.cwd, host(host_home));
            }
            go_modules::prepare(&control, self.objects, tree, self.cwd, host(host_home))
        })?;
        if let Some(advisory) = outcome.advisory {
            warnings.push(format!("warning: {advisory}.\n"));
        }
        Ok(if outcome.populated {
            proxy
        } else {
            "off".into()
        })
    }
}

fn file_proxy_url(home: &Path) -> io::Result<String> {
    let url = url::Url::from_file_path(home.join("go-proxy"))
        .map_err(|()| io::Error::other("invalid Go proxy path in job"))?;
    // Go splits the GOPROXY list on these characters before parsing a URL.
    Ok(url.as_str().replace(',', "%2C").replace('|', "%7C"))
}

pub(crate) fn set_go_proxy(env: &mut BTreeMap<String, String>, proxy: Option<&str>) {
    if let Some(proxy) = proxy {
        env.insert("GOPROXY".into(), proxy.into());
    } else {
        env.remove("GOPROXY");
    }
}

#[cfg(test)]
mod tests;
