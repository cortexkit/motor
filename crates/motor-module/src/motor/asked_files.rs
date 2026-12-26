//! Which returned files a job asked for. A server says which files it sends, but a
//! server or a job's machine can be taken over, and the names lead into the caller's
//! checkout. So every name comes from the job's own request.
use super::*;
use crate::agent_route::lexically_normal;

/// The files that a job asked for, in the order in which its server lists them.
pub(super) struct Asked {
    /// Absolute paths. `None` for a job that an older ck-motor stored without them.
    paths: Option<Vec<String>>,
    logged: bool,
}

/// The paths that a job's caller gets with the job, as it sent them. Empty if it asked
/// for none, and `None` if an older ck-motor stored the job and didn't say.
pub(crate) fn of(job: &crate::storage::Job) -> Option<Vec<String>> {
    match &job.return_requested {
        Some(paths) => Some(paths.clone()),
        None if job.return_cwd.is_none() && job.return_cap_bytes.is_none() => Some(Vec::new()),
        None => None,
    }
}

impl Asked {
    pub(super) fn new(job: Option<&crate::storage::Job>) -> Self {
        let paths = job.and_then(|job| {
            let paths = of(job)?;
            // An agent names files relative to its command's folder.
            let Some(cwd) = &job.return_cwd else {
                return Some(paths);
            };
            let absolute = |path: String| {
                let joined = Path::new(cwd).join(&path);
                lexically_normal(&joined).map_or(path, |path| path.to_string_lossy().into_owned())
            };
            Some(paths.into_iter().map(absolute).collect())
        });
        Self {
            paths,
            logged: false,
        }
    }

    /// Whether the job asked for a file at this place of its server's list.
    pub(super) fn has(&mut self, id: Uuid, index: usize) -> bool {
        let known = self.paths.as_ref().is_none_or(|paths| index < paths.len());
        if !known {
            self.drop_logged(id);
        }
        known
    }

    /// Gives a server's list of files the names from the request, and shortens it to
    /// as many. False if the job asked for no file.
    pub(super) fn keep<T>(
        &mut self,
        id: Uuid,
        files: &mut Vec<T>,
        name: impl Fn(&mut T) -> &mut String,
    ) -> bool {
        let Some(paths) = &self.paths else {
            return true;
        };
        let more = files.len() > paths.len();
        files.truncate(paths.len());
        for (file, path) in files.iter_mut().zip(paths) {
            name(file).clone_from(path);
        }
        let none = paths.is_empty();
        if more || none {
            self.drop_logged(id);
        }
        !none
    }

    fn drop_logged(&mut self, id: Uuid) {
        if !std::mem::replace(&mut self.logged, true) {
            tracing::warn!(job_id = %id, "dropped returned files that the job didn't ask for");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Job;

    fn kept(job: &Job, names: &[&str]) -> Option<Vec<String>> {
        let mut files: Vec<_> = names.iter().map(ToString::to_string).collect();
        let mut asked = Asked::new(Some(job));
        let some = asked.keep(Uuid::nil(), &mut files, |name| name);
        some.then_some(files)
    }

    #[test]
    fn a_servers_list_never_adds_or_names_a_file() {
        let logs = crate::logging::Captured::default();
        let _guard = crate::logging::scoped(logs.clone());
        let strange = ["/work/.envrc", "/work/.cargo/config.toml"];
        let none = Job::default();
        assert_eq!(of(&none), Some(Vec::new()));
        assert_eq!(kept(&none, &strange), None);
        assert!(!Asked::new(Some(&none)).has(Uuid::nil(), 0));

        let direct = Job {
            return_requested: Some(vec!["/work/out".into()]),
            return_cap_bytes: Some(1),
            ..Job::default()
        };
        assert_eq!(kept(&direct, &strange).unwrap(), ["/work/out"]);
        let mut asked = Asked::new(Some(&direct));
        assert!(asked.has(Uuid::nil(), 0));
        let before = logs.text().matches("didn't ask for").count();
        assert!(!asked.has(Uuid::nil(), 1) && !asked.has(Uuid::nil(), 2));
        assert_eq!(logs.text().matches("didn't ask for").count(), before + 1);

        let root = Path::new(if cfg!(windows) { r"C:\work" } else { "/work" });
        let cwd = root.join("crate");
        let agent = Job {
            return_requested: Some(vec!["./out/../report".into(), "../a".into()]),
            return_cwd: Some(cwd.to_str().unwrap().into()),
            ..Job::default()
        };
        assert_eq!(
            kept(&agent, &strange).unwrap(),
            [cwd.join("report"), root.join("a")].map(|path| path.to_string_lossy().into_owned())
        );
    }

    #[test]
    fn a_job_of_an_older_version_that_kept_no_list_still_gets_its_files() {
        let job = Job {
            return_cwd: Some("/work".into()),
            return_cap_bytes: Some(1),
            ..Job::default()
        };
        assert_eq!(of(&job), None);
        assert_eq!(kept(&job, &["/work/out"]).unwrap(), ["/work/out"]);
    }
}
