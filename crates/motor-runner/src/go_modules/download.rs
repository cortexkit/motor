//! Drives bounded transfer workers; only the setup thread mutates the planner
//! or makes verified artifacts visible outside staging.

#[cfg(test)]
mod tests;

use std::{
    collections::BTreeSet,
    fs::File,
    io,
    path::{Path, PathBuf},
    thread,
};

use super::{
    planner::{Advisory, Planner, Request, RequestKind},
    snapshot::Reader,
    staging::{self, Stage},
    transfer::{self, Budget, Problem, Transport},
    verify::{self, ExpandedBudget, VerifyError},
    Control, InputError, Outcome,
};

const WORKERS: usize = 4;

pub(super) fn prepare<T: Transport>(
    control: &Control<'_>,
    reader: Reader<'_>,
    cwd: &Path,
    parent: &Path,
    budget: Budget,
    transport: impl FnOnce() -> Result<T, Problem>,
) -> io::Result<Outcome> {
    check_setup(control)?;
    staging::check_parent(parent).map_err(staging_error)?;
    let mut warnings = BTreeSet::new();
    let mut planner = match Planner::new(control, reader, cwd) {
        Ok(planner) => planner,
        Err(error) => {
            warnings.insert(input_warning(control, error)?);
            check_setup(control)?;
            return Ok(outcome(false, warnings));
        }
    };
    let mut stage = None;
    let result = run(
        control,
        &mut planner,
        parent,
        &budget,
        transport,
        &mut stage,
        &mut warnings,
    )
    .and_then(|()| {
        check_setup(control)?;
        if let Some(stage) = &mut stage {
            stage.finish(parent, || check_setup(control))
        } else {
            Ok(false)
        }
    });
    if result.is_err() {
        if let Some(stage) = &mut stage {
            stage.discard().map_err(staging_error)?;
        }
    }
    let populated = result?;
    if let Some(problem) = budget.cutoff() {
        warnings.insert(problem_label(problem));
    }
    warnings.extend(planner.advisories().iter().copied().map(advisory_label));
    Ok(outcome(populated, warnings))
}

fn run<T: Transport>(
    control: &Control<'_>,
    planner: &mut Planner<'_>,
    parent: &Path,
    budget: &Budget,
    transport: impl FnOnce() -> Result<T, Problem>,
    stage: &mut Option<Stage>,
    warnings: &mut BTreeSet<&'static str>,
) -> io::Result<()> {
    let expanded = ExpandedBudget::default();
    let mut make_transport = Some(transport);
    let mut http = None;
    let mut sequence = 0;
    loop {
        check_setup(control)?;
        if budget.cutoff().is_some() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(WORKERS);
        let mut result = Ok(());
        for _ in 0..WORKERS {
            match planner.next_request() {
                Ok(Some(request)) => batch.push(request),
                Ok(None) => break,
                Err(error) => {
                    if matches!(error, InputError::StepLimit) {
                        budget.halt(Problem::StepLimit);
                    }
                    result = input_warning(control, error).map(|warning| {
                        warnings.insert(warning);
                    });
                    break;
                }
            }
        }
        if batch.is_empty() {
            return result;
        }

        // Make the transport and stage only once the planner has a request.
        if http.is_none() && result.is_ok() && budget.cutoff().is_none() {
            match make_transport.take().expect("one HTTP client")() {
                Ok(client) => {
                    http = Some(client);
                    match Stage::new(parent) {
                        Ok(new) => *stage = Some(new),
                        Err(error) => result = Err(staging_error(error)),
                    }
                }
                Err(problem) => budget.halt(problem),
            }
        }

        let results = match (&http, stage.as_ref()) {
            (Some(http), Some(stage)) if result.is_ok() && budget.cutoff().is_none() => {
                let worker = Worker {
                    control,
                    http,
                    stage,
                    graph: planner.graph_mode(),
                    budget,
                    expanded: &expanded,
                };
                worker.batch(batch, &mut sequence)
            }
            _ => batch
                .into_iter()
                .map(|request| (request, Ok(None)))
                .collect(),
        };
        for (request, artifact) in results {
            // Even when a cutoff or fatal error has already been found, pair
            // each issued metadata request with exactly one planner completion.
            let bytes = match &artifact {
                Ok(Some(Artifact::Mod(bytes))) => Some(bytes.as_slice()),
                _ => None,
            };
            let completed = if request.kind != RequestKind::Zip {
                planner.complete_mod(&request, bytes)
            } else {
                Ok(())
            };
            if result.is_ok() {
                result = accept(
                    control,
                    planner,
                    stage.as_mut(),
                    warnings,
                    &request,
                    artifact,
                    completed,
                );
            }
        }
        result?;
    }
}

enum Artifact {
    Mod(Vec<u8>),
    Zip(PathBuf),
}

type Finished = (Request, Result<Option<Artifact>, Problem>);

struct Worker<'a, 'b, T> {
    control: &'a Control<'b>,
    http: &'a T,
    stage: &'a Stage,
    graph: bool,
    budget: &'a Budget,
    expanded: &'a ExpandedBudget,
}

impl<T: Transport> Worker<'_, '_, T> {
    fn batch(&self, batch: Vec<Request>, sequence: &mut usize) -> Vec<Finished> {
        // Keep the issued request for completion even if a worker fails to
        // start or exits unexpectedly. Each worker owns its copy.
        let results = thread::scope(|scope| {
            let handles: Vec<_> = batch
                .iter()
                .cloned()
                .map(|request| {
                    *sequence += 1;
                    let id = *sequence;
                    let handle = thread::Builder::new()
                        .spawn_scoped(scope, move || self.process(&request, id));
                    if handle.is_err() {
                        self.budget.halt(Problem::Internal);
                    }
                    handle
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .map_err(|_| Problem::Internal)?
                        .join()
                        .map_err(|_| Problem::Internal)?
                        .map(Some)
                })
                .collect::<Vec<_>>()
        });
        batch.into_iter().zip(results).collect()
    }

    fn process(&self, request: &Request, sequence: usize) -> Result<Artifact, Problem> {
        let result = self.artifact(request, sequence);
        if let Err(
            problem @ (Problem::Stopped
            | Problem::Staging
            | Problem::Internal
            | Problem::StepLimit
            | Problem::ExpandedLimit),
        ) = result
        {
            self.budget.halt(problem);
        }
        result
    }

    fn artifact(&self, request: &Request, sequence: usize) -> Result<Artifact, Problem> {
        transfer::check(self.control)?;
        match request.kind {
            RequestKind::ReplayMod => {
                let file = self
                    .stage
                    .replay_mod(request, self.graph)
                    .map_err(|_| Problem::Staging)?;
                verify::verify_mod(self.control, request, file)
                    .map(Artifact::Mod)
                    .map_err(|error| match verification_problem(error) {
                        problem @ (Problem::Stopped | Problem::StepLimit | Problem::Internal) => {
                            problem
                        }
                        _ => Problem::Staging,
                    })
            }
            RequestKind::Mod => {
                let mut bytes = Vec::new();
                transfer::fetch(self.http, self.control, self.budget, request, &mut bytes)?;
                verify::verify_mod(self.control, request, &*bytes)
                    .map(Artifact::Mod)
                    .map_err(verification_problem)
            }
            RequestKind::Zip => {
                let (path, mut writable) =
                    self.stage.new_zip(sequence).map_err(|_| Problem::Staging)?;
                transfer::fetch(self.http, self.control, self.budget, request, &mut writable)?;
                drop(writable);
                let reader = File::open(&path).map_err(|_| Problem::Staging)?;
                verify::verify_zip(self.control, request, reader, self.expanded)
                    .map_err(verification_problem)?;
                Ok(Artifact::Zip(path))
            }
        }
    }
}

fn accept(
    control: &Control<'_>,
    planner: &Planner<'_>,
    stage: Option<&mut Stage>,
    warnings: &mut BTreeSet<&'static str>,
    request: &Request,
    artifact: Result<Option<Artifact>, Problem>,
    completed: Result<(), InputError>,
) -> io::Result<()> {
    check_setup(control)?;
    if let Err(error) = completed {
        warnings.insert(input_warning(control, error)?);
    }
    match artifact {
        Ok(Some(Artifact::Mod(bytes))) if request.kind == RequestKind::Mod => {
            stage
                .ok_or_else(internal_error)?
                .put_mod(request, &bytes, planner.keep_metadata(&request.pin))
                .map_err(staging_error)?;
        }
        Ok(Some(Artifact::Zip(path))) if request.kind == RequestKind::Zip => {
            stage
                .ok_or_else(internal_error)?
                .put_zip(request, &path, planner.graph_mode())
                .map_err(staging_error)?;
        }
        Ok(Some(Artifact::Mod(_))) if request.kind == RequestKind::ReplayMod => {}
        Ok(None) => {}
        Ok(Some(_)) | Err(Problem::Internal) => return Err(internal_error()),
        Err(Problem::Stopped) => {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Go preparation stopped",
            ))
        }
        Err(Problem::Staging) => return Err(io::Error::other("unsafe Go proxy staging")),
        Err(problem) => {
            warnings.insert(problem_label(problem));
        }
    }
    Ok(())
}

fn verification_problem(error: VerifyError) -> Problem {
    match error {
        VerifyError::Stopped => Problem::Stopped,
        VerifyError::StepLimit => Problem::StepLimit,
        VerifyError::TotalExpandedLimit => Problem::ExpandedLimit,
        VerifyError::ArtifactLimit => Problem::FileLimit,
        VerifyError::Structure => Problem::Structure,
        VerifyError::Digest => Problem::Digest,
        VerifyError::Read => Problem::Read,
        VerifyError::WrongKind => Problem::Internal,
    }
}

fn check_setup(control: &Control<'_>) -> io::Result<()> {
    control.check_setup().map_err(stop_error)
}

fn stop_error(error: io::Error) -> io::Error {
    // The setup watchdog uses a typed stop to distinguish cancellation from
    // a failure. Only that type is safe to forward without removing details.
    if crate::setup_control::is_stopped(&error) {
        error
    } else {
        io::Error::new(error.kind(), "Go preparation stopped")
    }
}

fn staging_error(_: io::Error) -> io::Error {
    io::Error::other("unsafe Go proxy staging")
}

fn internal_error() -> io::Error {
    io::Error::other("internal Go preparation failure")
}

fn input_warning(control: &Control<'_>, error: InputError) -> io::Result<&'static str> {
    match error {
        InputError::Stopped(error) => Err(stop_error(error)),
        InputError::StepLimit => {
            check_setup(control)?;
            Ok(problem_label(Problem::StepLimit))
        }
        InputError::Limit => Ok(advisory_label(Advisory::PlanningLimit)),
        InputError::Syntax => Ok("unsupported snapshot inputs"),
        InputError::Snapshot => Ok("unavailable snapshot inputs"),
        InputError::UnexpectedCompletion => Err(internal_error()),
    }
}

fn advisory_label(advisory: Advisory) -> &'static str {
    match advisory {
        Advisory::LocalUnavailable => "unavailable local module",
        Advisory::PrivateProject => {
            "not requesting an older version of this project from the public proxy"
        }
        Advisory::RejectedName => "rejected module name",
        Advisory::MissingOrConflictingSum => "missing or conflicting checksum",
        Advisory::UnsupportedGraph => "unsupported remote manifest",
        Advisory::PlanningLimit => "planning limit",
    }
}

fn problem_label(problem: Problem) -> &'static str {
    match problem {
        Problem::Transport => "proxy transport failure",
        Problem::Status => "unexpected proxy status",
        Problem::Redirect => "rejected proxy redirect",
        Problem::FileLimit => "artifact limit",
        Problem::DownloadLimit => "download byte limit",
        Problem::ExpandedLimit => "expanded byte limit",
        Problem::StepLimit => "preparation time limit",
        Problem::TransportCutoff => "transport failure cutoff",
        Problem::Structure => "invalid module archive",
        Problem::Digest => "checksum mismatch",
        Problem::Read => "unreadable artifact",
        Problem::Stopped | Problem::Staging | Problem::Internal => {
            "internal Go preparation failure"
        }
    }
}

fn outcome(populated: bool, warnings: BTreeSet<&'static str>) -> Outcome {
    let advisory = (!warnings.is_empty()).then(|| {
        format!(
            "Go proxy preparation incomplete: {}",
            warnings.into_iter().collect::<Vec<_>>().join(", ")
        )
    });
    Outcome {
        populated,
        advisory,
    }
}
