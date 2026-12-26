use super::{Job, State};
use motor_protocol::{Outcome, Platform, Ran, RunRequest, TerminalRecord};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;
use x509_cert::der::DateTime;

#[cfg(test)]
pub(crate) mod tests;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const RETENTION_MS: u64 = 30 * DAY_MS;

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Pending {
    caller: Option<String>,
    project: Option<String>,
    platform: Option<Platform>,
    vcpus: Option<u32>,
    memory_mib: Option<u64>,
    network: Option<bool>,
    submitted_at_ms: Option<u64>,
    started_at_ms: Option<u64>,
    lease_place: Option<String>,
    granted_memory_mib: Option<u64>,
}

impl Pending {
    pub(crate) fn caller(caller: &str, submitted_at_ms: u64) -> Self {
        Self {
            caller: Some(caller.into()),
            submitted_at_ms: Some(submitted_at_ms),
            ..Self::default()
        }
    }
    pub(crate) fn new(request: &RunRequest, caller: &str, submitted_at_ms: u64) -> Self {
        Self {
            project: Path::new(&request.repository_root)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            platform: match request.platform.as_ref() {
                None | Some(Platform::Linux) => Some(Platform::Linux),
                Some(Platform::Windows) => Some(Platform::Windows),
                Some(Platform::Macos) => Some(Platform::Macos),
                Some(_) => None,
            },
            vcpus: Some(request.weight_hint.unwrap_or(2)).filter(|n| *n > 0),
            memory_mib: request.memory_mib.filter(|n| *n > 0),
            network: Some(request.network.is_some()),
            ..Self::caller(caller, submitted_at_ms)
        }
    }
}

pub(super) struct History {
    root: PathBuf,
    attempted: BTreeMap<Uuid, String>,
    last_sweep_day: Option<u64>,
}

impl History {
    pub(super) fn open(root: &Path, state: &State, now: u64) -> Self {
        let mut history = Self {
            root: root.join("history"),
            attempted: BTreeMap::new(),
            last_sweep_day: None,
        };
        history.sweep(state, now);
        if let Err(error) = history.load_index() {
            tracing::warn!(%error, "could not read job history index");
        }
        history.record_expired_hosts(state, now);
        history
    }

    fn pending_path(&self, id: Uuid) -> PathBuf {
        self.root.join("pending").join(format!("{id}.json"))
    }

    /// The folder name of the job's repository and when its command started,
    /// both only while known.
    pub(super) fn project_and_start(&self, id: Uuid) -> (Option<String>, Option<u64>) {
        if let Ok(pending) = self.read_pending(id) {
            return (pending.project, pending.started_at_ms);
        }
        // The pending file is gone once a job ended; its history line stays.
        let Some(day) = self.attempted.get(&id) else {
            return (None, None);
        };
        #[derive(Deserialize)]
        struct Entry {
            job_id: Uuid,
            project: Option<String>,
        }
        let project = File::open(self.root.join(format!("jobs-{day}.jsonl")))
            .ok()
            .and_then(|file| {
                BufReader::new(file)
                    .lines()
                    .map_while(Result::ok)
                    .filter_map(|line| serde_json::from_str::<Entry>(&line).ok())
                    .find(|entry| entry.job_id == id)
            })
            .and_then(|entry| entry.project);
        (project, None)
    }

    fn read_pending(&self, id: Uuid) -> io::Result<Pending> {
        serde_json::from_reader(File::open(self.pending_path(id))?).map_err(io::Error::other)
    }

    pub(super) fn save_pending(&self, id: Uuid, pending: Pending) {
        let path = self.pending_path(id);
        let temp = path.with_extension("tmp");
        let result = (|| {
            fs::create_dir_all(path.parent().expect("pending path has a parent"))?;
            let mut file = File::create(&temp)?;
            serde_json::to_writer(&mut file, &pending)?;
            file.sync_all()?;
            fs::rename(&temp, &path)
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(temp);
            tracing::warn!(job_id = %id, %error, "could not save pending job history metadata");
        }
    }

    pub(super) fn started(&self, id: Uuid, started_at_ms: u64) {
        if started_at_ms > 0 {
            if let Ok(mut pending) = self.read_pending(id) {
                if pending.started_at_ms.is_none() {
                    pending.started_at_ms = Some(started_at_ms);
                    self.save_pending(id, pending);
                }
            }
        }
    }

    pub(super) fn lease(&self, id: Uuid, placement: &motor_lease::Placement, memory_mib: u64) {
        if let Ok(mut pending) = self.read_pending(id) {
            pending.lease_place = Some(hosted_place(placement));
            pending.granted_memory_mib = Some(memory_mib).filter(|n| *n > 0);
            self.save_pending(id, pending);
        }
    }

    pub(super) fn finish(&mut self, id: Uuid, job: &Job, terminal: &TerminalRecord, now: u64) {
        if !self.attempted.contains_key(&id) {
            if let Err(error) = self.append(id, job, terminal, now) {
                tracing::warn!(job_id = %id, %error, "could not append finished job history");
            }
        }
        let _ = fs::remove_file(self.pending_path(id));
    }

    fn append(
        &mut self,
        id: Uuid,
        job: &Job,
        terminal: &TerminalRecord,
        now: u64,
    ) -> io::Result<()> {
        let (day, finished_at) = utc(now)?;
        // Expiry and retirement can both settle a placeholder. Do not retry a
        // failed append or repeat its warning when these observers overlap.
        self.attempted.insert(id, day.clone());
        let pending = self.read_pending(id).unwrap_or_default();
        let line = Line::new(id, finished_at, now, pending, job, terminal)?;
        let mut bytes = serde_json::to_vec(&line)?;
        bytes.push(b'\n');
        fs::create_dir_all(&self.root)?;
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.root.join(format!("jobs-{day}.jsonl")))?
            .write_all(&bytes)?;
        Ok(())
    }

    fn load_index(&mut self) -> io::Result<()> {
        #[derive(Deserialize)]
        struct Entry {
            job_id: Uuid,
        }
        for file in read_dir(&self.root)? {
            let file = file?;
            if let Some(day) = history_day(&file.file_name()) {
                for line in BufReader::new(File::open(file.path())?).lines() {
                    // A partial line left by an interrupted append is not a record.
                    if let Ok(entry) = serde_json::from_str::<Entry>(&line?) {
                        self.attempted.insert(entry.job_id, day.clone());
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn sweep(&mut self, state: &State, now: u64) {
        let day = now / DAY_MS;
        if self.last_sweep_day == Some(day) {
            return;
        }
        self.last_sweep_day = Some(day);
        if let Err(error) = self.sweep_files(state, now) {
            tracing::warn!(%error, "could not sweep job history");
        }
    }

    pub(super) fn record_expired_hosts(&mut self, state: &State, now: u64) {
        for (id, job) in &state.jobs {
            if self.attempted.contains_key(id) || final_terminal(job).is_some() {
                continue;
            }
            let deadline = job
                .hosted
                .as_ref()
                .and_then(|route| route.reattach_deadline_s());
            if deadline.is_some_and(|deadline| now / 1000 >= deadline) {
                if let Some(terminal) = hosted_terminal(job) {
                    // This placeholder was already journaled. A settled booking
                    // may have no live follow or recovery task left to notice
                    // the end of its replay window.
                    self.finish(*id, job, terminal, now);
                }
            }
        }
    }

    fn sweep_files(&mut self, state: &State, now: u64) -> io::Result<()> {
        let (cutoff, _) = utc(now.saturating_sub(RETENTION_MS))?;
        for file in read_dir(&self.root)? {
            let file = file?;
            if history_day(&file.file_name()).is_some_and(|date| date < cutoff) {
                fs::remove_file(file.path())?;
            }
        }
        self.attempted.retain(|_, date| *date >= cutoff);
        for file in read_dir(&self.root.join("pending"))? {
            let path = file?.path();
            let Some(id) = path
                .file_stem()
                .and_then(|name| name.to_str())
                .and_then(|name| name.parse::<Uuid>().ok())
            else {
                continue;
            };
            match path.extension().and_then(|ext| ext.to_str()) {
                Some("json") if state.active_jobs.contains_key(&id) => {}
                Some("json")
                    if state
                        .jobs
                        .get(&id)
                        .is_some_and(|job| final_terminal(job).is_none()) => {}
                Some("json" | "tmp") => fs::remove_file(path)?,
                _ => {}
            }
        }
        Ok(())
    }
}

fn read_dir(path: &Path) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
    match fs::read_dir(path) {
        Ok(entries) => Ok(Some(entries).into_iter().flatten()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None.into_iter().flatten()),
        Err(error) => Err(error),
    }
}

fn history_day(name: &std::ffi::OsStr) -> Option<String> {
    let day = name
        .to_str()?
        .strip_prefix("jobs-")?
        .strip_suffix(".jsonl")?;
    format!("{day}T00:00:00Z").parse::<DateTime>().ok()?;
    (day.len() == 10).then(|| day.into())
}

pub(super) fn final_terminal(job: &Job) -> Option<&TerminalRecord> {
    job.local_terminal
        .as_ref()
        .or(job.remote_terminal.as_ref())
        .or_else(|| {
            let route = job.hosted.as_ref()?;
            let terminal = hosted_terminal(job)?;
            // Cancel acknowledgment does not prove execution ended, even if a
            // caller already received the provisional result. Wait for a runner
            // result or evidence that no newer result can be recovered.
            (route.has_real_terminal()
                || route.finish_done
                || matches!(
                    route.hosted_code.as_deref(),
                    Some("hosted_sandbox_lost" | "hosted_broker_refused")
                ))
            .then_some(terminal)
        })
}

pub(super) fn hosted_terminal(job: &Job) -> Option<&TerminalRecord> {
    let route = job
        .hosted
        .as_ref()
        .filter(|_| job.build_server_job_id.is_none())?;
    // A job that has not sent Run to the hosted runner can still replace its
    // booking. The refusal or retirement that ends it records a local terminal.
    route.terminal.as_ref().filter(|_| route.run_sent())
}

#[derive(Serialize)]
struct Line {
    job_id: Uuid,
    finished_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform: Option<Platform>,
    #[serde(skip_serializing_if = "Option::is_none")]
    place: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checkout_copy: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vcpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_mib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    network: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    queued_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_ms: Option<u64>,
    outcome: serde_json::Value,
}

impl Line {
    fn new(
        id: Uuid,
        finished_at: String,
        now: u64,
        pending: Pending,
        job: &Job,
        terminal: &TerminalRecord,
    ) -> serde_json::Result<Self> {
        let hosted = job
            .hosted
            .as_ref()
            .filter(|_| job.build_server_job_id.is_none());
        let hosted_place = hosted.and_then(|r| r.placement.as_ref()).map(hosted_place);
        let granted = hosted_place
            .as_ref()
            .filter(|place| Some(*place) == pending.lease_place.as_ref())
            .and(pending.granted_memory_mib);
        let started = pending
            .started_at_ms
            .or_else(|| hosted.and_then(|r| r.started_at_ms))
            .filter(|n| *n > 0);
        let known_runtime = matches!(
            terminal.outcome,
            Outcome::Exit { .. } | Outcome::WindowsExit { .. } | Outcome::Signal { .. }
        ) || terminal
            .ran
            .as_ref()
            .is_some_and(|ran| !matches!(ran, Ran::None | Ran::Unknown(_)));
        Ok(Self {
            job_id: id,
            finished_at,
            caller: pending
                .caller
                .or_else(|| job.direct_secret_hash.is_some().then(|| "direct".into())),
            project: pending.project,
            platform: pending
                .platform
                .or_else(|| job.platform())
                .or_else(|| job.hosted.is_some().then_some(Platform::Linux)),
            place: hosted_place.or_else(|| {
                job.runner_instance
                    .as_ref()
                    .filter(|name| !name.is_empty())
                    .cloned()
            }),
            checkout_copy: hosted.and_then(|r| r.workspace_slot),
            vcpus: pending.vcpus,
            memory_mib: pending.memory_mib.or(granted),
            network: pending.network,
            queued_ms: started
                .zip(pending.submitted_at_ms)
                .and_then(|(start, submit)| start.checked_sub(submit)),
            run_ms: if known_runtime {
                Some(terminal.wall_ms)
            } else {
                started.and_then(|start| now.checked_sub(start))
            },
            total_ms: pending
                .submitted_at_ms
                .and_then(|submit| now.checked_sub(submit)),
            outcome: outcome(&terminal.outcome)?,
        })
    }
}

fn outcome(outcome: &Outcome) -> serde_json::Result<serde_json::Value> {
    let mut value = serde_json::to_value(outcome)?;
    if let Some(fields) = value.as_object_mut() {
        if let Some(signal) = fields.remove("signal") {
            fields.insert("code".into(), signal);
        }
        fields.retain(|name, _| matches!(name.as_str(), "type" | "code" | "reason"));
    }
    Ok(value)
}

pub(super) fn utc(ms: u64) -> io::Result<(String, String)> {
    let dt =
        DateTime::from_unix_duration(Duration::from_secs(ms / 1000)).map_err(io::Error::other)?;
    let day = format!("{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.day());
    let stamp = format!(
        "{day}T{:02}:{:02}:{:02}.{:03}Z",
        dt.hour(),
        dt.minutes(),
        dt.seconds(),
        ms % 1000
    );
    Ok((day, stamp))
}

fn hosted_place(placement: &motor_lease::Placement) -> String {
    if let Some(machine) = placement.host.strip_prefix("boat:") {
        format!("boat/{machine}")
    } else if let Some(vm) = &placement.vm {
        format!("{}/{vm}", placement.host)
    } else {
        placement.host.clone()
    }
}
