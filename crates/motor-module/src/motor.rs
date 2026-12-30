use crate::{
    allowed_env,
    caller_paths::CALLER,
    diagnostics::{record_unreachable, UnreachableStep},
    hosted::queue_budget::QueueBudget,
    snapshot::{self, Snapshots},
    storage::{Job, JobAttribution, JobLease, Storage},
    transport::{Channel, Incoming, InstanceConnector},
    Config, Connector,
};
use motor_protocol::*;
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    sync::{mpsc, watch},
};

pub struct JobStream {
    pub job_id: Uuid,
    pub records: mpsc::Receiver<io::Result<StreamRecord>>,
    storage: Arc<Storage>,
    wake: watch::Sender<bool>,
    _lease: JobLease,
}
impl JobStream {
    pub(crate) fn storage(&self) -> Arc<Storage> {
        self.storage.clone()
    }
    pub fn hosted_state(&self) -> Option<crate::HostedJobState> {
        self.storage.job(self.job_id).and_then(|j| j.hosted_route())
    }
    pub fn return_result(&self) -> Option<ReturnResult> {
        self.storage.job(self.job_id).and_then(|j| j.return_result)
    }
    /// Record terminal delivery only after the consumer has successfully handled
    /// the terminal record. Merely queueing a record does not count as delivery.
    pub fn acknowledge_terminal(&self) -> io::Result<()> {
        self.storage.terminal_delivered(self.job_id)
    }
    /// Persist before waking the attached task. Dropping a stream is a detach,
    /// not a cancel; only this explicit operation records cancellation intent.
    pub fn cancel(&self) -> io::Result<()> {
        self.storage.cancel(self.job_id, true)?;
        if self.hosted_state().is_some() {
            tracing::info!(job_id = %self.job_id, step = "cancel", cause = "caller requested cancellation", "hosted cancellation requested");
        }
        let _ = self.wake.send(true);
        Ok(())
    }
}

/// A step of a job as a box of one size. What it holds then counts neither for the
/// stack frame of its caller nor for the depth of the caller's type.
type JobFuture<'a, T = io::Result<()>> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

#[derive(Clone)]
pub struct Motor {
    config: Config,
    storage: Arc<Storage>,
    connector: Option<Arc<dyn Connector>>,
    spool_root: PathBuf,
    git_dependency_cache: crate::git_dependency_cache::Cache,
    packing: crate::packing::Packing,
    account_tokens: Option<Arc<crate::AccountTokens>>,
    /// Build-server jobs whose cancel `cancel` is delivering on its own
    /// connection right now. The job's stream leaves that delivery alone and
    /// keeps reading. If it sent a second cancel instead, it would wait for
    /// that reply and then reattach before it could read the terminal.
    cancels_in_flight: Arc<std::sync::Mutex<std::collections::HashMap<Uuid, usize>>>,
    /// Detached callers and settlement recovery share delivery of a hosted
    /// cancellation, including its failure, instead of racing separate attaches.
    hosted_cancels: Arc<std::sync::Mutex<std::collections::HashMap<Uuid, CancelDelivery>>>,
    /// Attach waits until the submission owner has finished admission.
    submissions: Arc<std::sync::Mutex<std::collections::HashMap<Uuid, SubmissionSignals>>>,
    hosted_cleanup: Arc<hosted_cleanup::Cleanup>,
    hosted_results:
        Arc<std::sync::Mutex<std::collections::HashMap<Uuid, Arc<hosted_result::Owner>>>>,
    #[cfg(test)]
    hosted_connector: Option<Arc<dyn Connector>>,
    #[cfg(any(test, feature = "operator-direct-probe"))]
    test_fixture_direct_route: bool,
    keyed_admissions: Arc<std::sync::Mutex<()>>,
    health_progress:
        Arc<std::sync::Mutex<std::collections::HashMap<Uuid, (Platform, progress::Reporter)>>>,
    health_probes: Arc<std::sync::Mutex<std::collections::HashMap<Uuid, health::Probe>>>,
    refused_attaches:
        Arc<std::sync::Mutex<std::collections::HashMap<Uuid, refused_attach::Refused>>>,
    wsl: crate::wsl::Checks,
}
/// File bytes in one uploaded bundle chunk. A server can turn a chunk that came
/// as a payload record into a JSON frame, so the limit for a frame counts for the
/// chunk in base64 with its other fields, not only for the bytes sent here.
const UPLOAD_CHUNK_BYTES: usize = 64 * 1024;
const _: () = assert!(UPLOAD_CHUNK_BYTES.div_ceil(3) * 4 + 1024 <= motor_protocol::MAX_FRAME_BYTES);

fn is_offline(network: &Network) -> bool {
    // Older protocol types preserve this wire value as an unknown mode.
    String::from(network.clone()) == "offline"
}

mod agent_run;
pub(crate) mod builds;
pub(crate) mod cancel_any;
#[cfg(test)]
mod copy_choice_tests;
mod direct_placement;
pub(crate) mod find_job;
pub(crate) mod first;
mod health;
#[cfg(test)]
mod packing_tests;
#[cfg(test)]
mod placement_cancel_tests;
pub(crate) mod progress;
#[cfg(test)]
mod progress_tests;
pub(crate) mod submission_key;
#[cfg(test)]
#[path = "motor/upload_activity_tests.rs"]
mod upload_activity_tests;
#[cfg(all(test, target_os = "linux"))]
mod upload_cancel_tests;
pub(crate) mod wait_cause;

struct Submission {
    motor: Motor,
    id: Uuid,
}

struct SubmissionSignals {
    ready: watch::Sender<()>,
    resuming: Option<restart::Resuming>,
}
impl Drop for Submission {
    fn drop(&mut self) {
        self.motor.submission_ready(self.id);
        self.motor.recover_hosted(self.id);
    }
}

/// Marks one `Motor::cancel` call delivering a build-server job's cancel.
struct CancelInFlight {
    cancels: Arc<std::sync::Mutex<std::collections::HashMap<Uuid, usize>>>,
    id: Uuid,
}

type CancelDelivery = watch::Receiver<Option<Result<(), (io::ErrorKind, String)>>>;

impl Drop for CancelInFlight {
    fn drop(&mut self) {
        let mut cancels = self.cancels.lock().unwrap();
        if let Some(count) = cancels.get_mut(&self.id) {
            *count -= 1;
            if *count == 0 {
                cancels.remove(&self.id);
            }
        }
    }
}
mod finished_replay;
pub(crate) use finished_replay::OutputUnavailable;
#[cfg(test)]
pub(crate) use finished_replay::{OUT_OF_REACH_NOTICE, REFUSED_NOTICE};
mod refused_attach;
pub(crate) use refused_attach::{is_result_notice, RESULT_NOT_FETCHED};
pub(crate) mod asked_files;
#[cfg(test)]
#[path = "hosted/account/boundary_tests.rs"]
mod hosted_account_tests;
mod hosted_cleanup;
#[cfg(test)]
mod hosted_released_tests;
mod hosted_result;
mod inputs_captured;
mod refusal;
mod restart;
mod run_capture;
use inputs_captured::Audience;
use run_capture::snapshot_refusal_detail;
#[derive(Clone, Copy, PartialEq, Eq)]
enum GatePolicy {
    Ordinary,
    HostOnly,
    AllowSpill,
}

/// How long a job waits for a machine when its request sets no limit. The line
/// goes by age, so a job that gives up and is submitted again starts at its end;
/// a short default would send jobs around in circles on a day when the line is
/// hours long.
const DEFAULT_QUEUE_WAIT_S: u64 = 12 * 60 * 60;

impl Motor {
    /// Keep a request's settings through queueing and execution while sharing
    /// the original store, connectors and job coordination state.
    pub(crate) fn with_request_config(&self, config: Config) -> Self {
        Self {
            config,
            ..self.clone()
        }
    }
    pub fn with_module_secrets(self, resolver: Arc<dyn crate::vault::ModuleSecrets>) -> Self {
        self.storage.hosted_salt.set_resolver(resolver);
        self
    }
    pub(crate) fn hosted_salt(&self) -> &crate::hosted_salt::HostedSalt {
        &self.storage.hosted_salt
    }
    #[cfg(test)]
    pub(crate) fn set_connector(&mut self, connector: Arc<dyn Connector>) {
        self.connector = Some(connector);
    }
    pub fn open(config: Config, storage_root: &Path) -> io::Result<Self> {
        Self::open_inner(config, storage_root, None)
    }
    pub fn with_connector(
        config: Config,
        storage_root: &Path,
        connector: Arc<dyn Connector>,
    ) -> io::Result<Self> {
        Self::open_inner(config, storage_root, Some(connector))
    }
    fn open_inner(
        config: Config,
        storage_root: &Path,
        connector: Option<Arc<dyn Connector>>,
    ) -> io::Result<Self> {
        config.validate()?;
        let storage = Arc::new(Storage::open(storage_root)?);
        let spool_root = storage_root.join("spools");
        if let Err(error) = snapshot::Spool::sweep(&spool_root) {
            tracing::warn!(%error, "could not sweep old transfer spools");
        }
        let git_dependency_cache = crate::git_dependency_cache::Cache::new(storage_root);
        git_dependency_cache.cleanup();
        Ok(Self {
            config,
            storage,
            connector,
            spool_root,
            git_dependency_cache,
            packing: crate::packing::Packing::default(),
            account_tokens: None,
            cancels_in_flight: Arc::default(),
            hosted_cancels: Arc::default(),
            submissions: Arc::default(),
            hosted_cleanup: Arc::default(),
            hosted_results: Arc::default(),
            #[cfg(test)]
            hosted_connector: None,
            #[cfg(any(test, feature = "operator-direct-probe"))]
            test_fixture_direct_route: false,
            keyed_admissions: Arc::default(),
            health_probes: Arc::default(),
            refused_attaches: Arc::default(),
            health_progress: Arc::default(),
            wsl: crate::wsl::Checks::default(),
        })
    }
    #[cfg(any(test, feature = "operator-direct-probe"))]
    pub(crate) fn test_fixture_direct_route(mut self) -> Self {
        // The shared direct protocol serves test fixtures and operator-pinned probes only.
        self.test_fixture_direct_route = true;
        self
    }
    #[cfg(any(test, feature = "operator-direct-probe"))]
    pub(crate) fn with_test_fixture_direct_route(
        config: Config,
        storage_root: &Path,
        connector: Arc<dyn Connector>,
    ) -> io::Result<Self> {
        Self::with_connector(config, storage_root, connector).map(Self::test_fixture_direct_route)
    }

    /// Open an operator-only direct probe through the operator's own pinned SSH forward.
    ///
    /// This constructor lets the Boat image qualification probe talk to a runner
    /// without a hosted lease.
    /// It must never be used by the daemon or CLI.
    #[cfg(feature = "operator-direct-probe")]
    pub fn with_operator_direct_probe(
        config: Config,
        storage_root: &Path,
        connector: Arc<dyn Connector>,
    ) -> io::Result<Self> {
        Self::with_test_fixture_direct_route(config, storage_root, connector)
    }
    pub fn with_account_tokens(mut self, tokens: Arc<crate::AccountTokens>) -> Self {
        self.account_tokens = Some(tokens);
        self
    }
    pub(crate) async fn resume_finishes(&self) {
        self.restart_hosted_placement();
        // A stored unknown terminal can still have unconfirmed cancellation.
        // Resume it before settlement closes the Boat runner's attach endpoint.
        for id in self.storage.pending_hosted_cancels() {
            self.recover_hosted(id);
        }
        // Detached Boat jobs still own their bookings. Recover the full
        // inventory so their host deadlines are watched even if nobody attaches
        // after a restart; cleanup leaves live jobs alone until then.
        for id in self.storage.unsettled_hosted() {
            self.recover_hosted(id);
        }
    }
    fn hosted_client(&self, state: crate::HostedJobState) -> crate::hosted::Client {
        let motor = self.clone();
        let client = crate::hosted::Client::new(state)
            .with_account_tokens(self.account_tokens.clone())
            .with_booking_gate(self.hosted_cleanup.booking_open.clone())
            .with_release_recovery(Arc::new(move |id| motor.recover_hosted_releases(id)));
        #[cfg(test)]
        let client = client.with_connector(self.hosted_connector.clone());
        client
    }
    pub fn run(&self, request: RunRequest) -> io::Result<JobStream> {
        self.run_attributed(request, None)
    }
    pub(crate) fn run_attributed(
        &self,
        request: RunRequest,
        attribution: Option<JobAttribution>,
    ) -> io::Result<JobStream> {
        self.run_classified(
            request,
            (attribution, None),
            false,
            false,
            crate::ReturnOptions::default(),
        )
    }
    #[cfg(test)]
    pub(crate) fn run_direct(
        &self,
        request: RunRequest,
        attribution: Option<JobAttribution>,
    ) -> io::Result<JobStream> {
        self.run_classified(
            request,
            (attribution, None),
            true,
            false,
            crate::ReturnOptions::default(),
        )
    }
    pub fn run_with_returns(
        &self,
        request: RunRequest,
        returns: crate::ReturnOptions,
    ) -> io::Result<JobStream> {
        self.run_classified(request, (None, None), false, false, returns)
    }
    /// Send one direct job straight to a hosted lease, to test the hosted
    /// path. The lease avoids no host, is not retried for
    /// capacity, and a lease that can't be granted or connected refuses the
    /// job instead of falling back to the build server.
    #[cfg(test)]
    pub(crate) fn run_direct_hosted(
        &self,
        request: RunRequest,
        attribution: Option<JobAttribution>,
        returns: crate::ReturnOptions,
    ) -> io::Result<JobStream> {
        self.run_classified(request, (attribution, None), true, true, returns)
    }
    pub(crate) fn run_direct_authorized(
        &self,
        request: RunRequest,
        attribution: Option<JobAttribution>,
        returns: crate::ReturnOptions,
        hosted: bool,
        allow_spill: bool,
        secret_hash: [u8; 32],
    ) -> io::Result<JobStream> {
        self.run_classified_keyed(
            request,
            (attribution, Some(secret_hash)),
            if allow_spill {
                GatePolicy::AllowSpill
            } else {
                GatePolicy::HostOnly
            },
            hosted,
            false,
            None,
            returns,
            agent_run::Submitter::direct(),
        )
    }
    fn effective_network(&self, request: &RunRequest) -> Option<Network> {
        match &request.network {
            Some(network) if is_offline(network) => None,
            Some(network) => Some(network.clone()),
            None => (self.config.network_routing
                && self.config.linux_jobs_online_by_default
                && matches!(request.platform, None | Some(Platform::Linux)))
            .then_some(Network::Outbound),
        }
    }

    pub(crate) fn boat_only_refusal(&self, request: &RunRequest) -> Option<&'static str> {
        if !matches!(request.platform, None | Some(Platform::Linux)) {
            Some("--boat-only requires a Linux job")
        } else if self.effective_network(request).is_some() {
            if request.network.is_some() {
                Some("--boat-only requires a network-free job; --net is not spill-eligible")
            } else {
                Some("--boat-only requires a network-free job; Linux jobs are online by default in your Remote Builds settings; use --offline")
            }
        } else if request.queue_wait_limit_s.is_some() {
            Some("--boat-only can't be combined with --queue-wait")
        } else if request.timeout.is_none() {
            Some("--boat-only requires a timeout")
        } else if request
            .timeout
            .is_some_and(|s| s > crate::hosted::BOAT_MAX_TIMEOUT_S)
        {
            Some("--boat-only timeout exceeds ck-motor's spill-eligible timeout limit")
        } else {
            None
        }
    }

    pub(crate) fn run_direct_pinned(
        &self,
        request: RunRequest,
        attribution: Option<JobAttribution>,
        returns: crate::ReturnOptions,
        secret_hash: Option<[u8; 32]>,
        placement: motor_lease::Placement,
    ) -> io::Result<JobStream> {
        if !matches!(request.platform, None | Some(Platform::Linux))
            || !crate::hosted::valid_hint(&placement)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "placement requires a Linux job and a valid HOST/VM",
            ));
        }
        self.run_classified_keyed(
            request,
            (attribution, secret_hash),
            GatePolicy::HostOnly,
            false,
            false,
            Some(placement),
            returns,
            agent_run::Submitter::direct(),
        )
    }

    pub(crate) fn run_direct_boat_only_authorized(
        &self,
        request: RunRequest,
        attribution: Option<JobAttribution>,
        returns: crate::ReturnOptions,
        secret_hash: [u8; 32],
    ) -> io::Result<JobStream> {
        if let Some(message) = self.boat_only_refusal(&request) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, message));
        }
        // Gate priority orders first-party work. Boat-only jobs never enter
        // that queue and must retain the normal non-gate spill policy.
        self.run_classified_keyed(
            request,
            (attribution, Some(secret_hash)),
            GatePolicy::Ordinary,
            true,
            true,
            None,
            returns,
            agent_run::Submitter::direct(),
        )
    }

    pub(crate) fn shutdown_storage(&self) -> io::Result<()> {
        self.storage.shutdown()
    }
    /// Drops this handle and waits until the tasks it spawned have dropped
    /// their clones too, which closes the store and frees its lease.
    ///
    /// A job's task can still be finishing (and holding its `Motor` clone)
    /// after the caller has read the job's terminal record, so a test that
    /// reopens the same store right away must wait for that, not retry.
    #[cfg(test)]
    pub(crate) async fn close(self) {
        self.stop_hosted_cleanup_for_test().await;
        // Model process loss without settling bookings or acknowledging cancels.
        // Graceful shutdown is exercised separately through shutdown_hosted.
        self.hosted_cleanup.shutdown.send_replace(true);
        self.stop_hosted_results().await;
        // Keep the last store reference here so its destructor and lease release
        // finish synchronously before a test reopens the same directory.
        let storage = self.storage.clone();
        drop(self);
        tokio::time::timeout(Duration::from_secs(30), async {
            while Arc::strong_count(&storage) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the motor's tasks still hold its store after 30s");
        drop(storage);
    }
    pub(crate) fn direct_authorized(&self, id: Uuid, secret: Option<&str>) -> bool {
        self.storage.direct_authorized(id, secret)
    }
    fn run_classified(
        &self,
        request: RunRequest,
        identity: (Option<JobAttribution>, Option<[u8; 32]>),
        gate_job: bool,
        hosted_test: bool,
        returns: crate::ReturnOptions,
    ) -> io::Result<JobStream> {
        self.run_classified_keyed(
            request,
            identity,
            if gate_job {
                GatePolicy::HostOnly
            } else {
                GatePolicy::Ordinary
            },
            hosted_test,
            false,
            None,
            returns,
            agent_run::Submitter::direct(),
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn run_classified_keyed(
        &self,
        mut request: RunRequest,
        identity: (Option<JobAttribution>, Option<[u8; 32]>),
        gate: GatePolicy,
        hosted_test: bool,
        boat_only: bool,
        placement: Option<motor_lease::Placement>,
        mut returns: crate::ReturnOptions,
        submitter: agent_run::Submitter,
    ) -> io::Result<JobStream> {
        let agent_run::Submitter {
            name: caller,
            key,
            agent_returns,
        } = submitter;
        CALLER.settle(&mut request, &mut returns.return_paths);
        let submitted_at_ms = crate::storage::now_ms();
        let gate_job = gate != GatePolicy::Ordinary;
        let (attribution, secret_hash) = identity;
        // Resolve once before placement and save the same network for Run and resume.
        request.network = self.effective_network(&request);
        let memory_refusal = (request.memory_mib.is_some() && !self.config.memory_sizes)
            .then(crate::setting_refusals::memory_sizes_off);
        let linux = matches!(request.platform, None | Some(Platform::Linux));
        #[cfg(any(test, feature = "operator-direct-probe"))]
        let linux = linux && !self.test_fixture_direct_route;
        let fixed_vm = crate::hosted::fixed_vm(request.platform.as_ref());
        let fleet = linux || fixed_vm;
        let wsl_refusal = self.wsl.refusal(
            [
                &request.workspace_key,
                &request.repository_root,
                &request.cwd,
            ]
            .into_iter()
            .chain(request.siblings.iter())
            .map(Path::new),
        );
        let fleet_refusal = if fleet {
            crate::hosted::validate(&request).err().map(|error| {
                (
                    error.reason(),
                    crate::hosted::validation_detail(&request, error, CALLER),
                )
            })
        } else {
            None
        };
        // An oversized VM request gets the concrete size refusal.
        let memory_refusal = memory_refusal.filter(|_| !fixed_vm || fleet_refusal.is_none());
        let mut env_not_forwarded: Vec<_> = request
            .env
            .keys()
            .filter(|name| !allowed_env(name))
            .cloned()
            .collect();
        env_not_forwarded.sort();
        env_not_forwarded.dedup();
        // Filter before the request can enter storage, logging, or a wire frame.
        request.env.retain(|name, _| allowed_env(name));
        let id = Uuid::now_v7();
        // An explicit limit wins for every job, direct runs (`--queue-wait`)
        // included. The default ignores the command's timeout, because even a
        // short command can stand in a long line.
        let wait = request.queue_wait_limit_s.unwrap_or(DEFAULT_QUEUE_WAIT_S);
        #[cfg(not(any(test, feature = "operator-direct-probe")))]
        let instance = None;
        #[cfg(any(test, feature = "operator-direct-probe"))]
        let instance =
            (self.test_fixture_direct_route && !fleet).then(|| self.config.runner_instance.clone());
        let mut route = crate::HostedJobState::new(&self.config);
        route.hosted_no_fallback = true;
        route.queue_budget = Some(Default::default());
        let mut pinned = false;
        let route = if wsl_refusal.is_none() && hosted_test {
            route.hosted_test = true;
            route.boat_only = boat_only;
            Some(route)
        } else if let Some(placement) = placement.filter(|_| wsl_refusal.is_none()) {
            route.repository_routed = true;
            route.repository_placement_hint = Some(placement);
            pinned = true;
            Some(route)
        } else if fleet {
            route.fleet_routed = true;
            // Opting in to overflow does not remove a job's priority in the tenant's queue.
            route.fleet_no_spill =
                fixed_vm || gate == GatePolicy::HostOnly || request.network.is_some();
            Some(route)
        } else {
            None
        };
        let resume = match &route {
            Some(_) => Some(serde_json::to_value(restart::ResumeData {
                request: &request,
                returns: &returns,
                caller: &caller,
                submitted_at_ms,
                capture: None,
                env_not_forwarded: env_not_forwarded.clone(),
            })?),
            None => None,
        };
        let (return_cwd, return_requested) = match agent_returns {
            Some(agent) => (Some(agent.cwd), agent.requested),
            None => (
                None,
                (!returns.return_paths.is_empty()).then(|| returns.return_paths.clone()),
            ),
        };
        let now = crate::storage::now_ms();
        let job = Job {
            gate_job,
            queue_wait_limit_s: wait,
            attribution,
            runner_instance: instance,
            direct_secret_hash: secret_hash,
            health_deadline_ms: Some(crate::storage::health_deadline_ms(
                wait,
                request.timeout,
                now,
            )),
            submission: key,
            hosted: route,
            retain_until_ms: Some(crate::storage::retain_until_ms(now)),
            workspace_key: Some(request.workspace_key.clone()),
            return_cwd,
            return_requested,
            return_cap_bytes: (!returns.return_paths.is_empty())
                .then_some(returns.return_max_bytes),
            resume,
            ..Job::default()
        };
        let submission = self.submission(id);
        self.storage.insert_job(id, job)?;
        self.storage.history_pending(
            id,
            crate::storage::history::Pending::new(&request, &caller, submitted_at_ms),
        );
        if pinned {
            tracing::info!(job_id = %id, "routed to a pinned hosted placement");
        }
        let (mut stream, caller_tx, caller_wake) = self.stream(id);
        let owner = self
            .hosted_state(id)
            .map(|_| self.reserve_hosted_result(id, 0));
        let (tx, rx, records) = if let Some(owner) = &owner {
            let (tx, records) = mpsc::channel(32);
            stream.wake = owner.wake.clone();
            self.subscribe_hosted_result(id, owner.clone(), 0, Audience::Submitter, caller_tx);
            (tx, owner.wake.subscribe(), Some(records))
        } else {
            (caller_tx, caller_wake, None)
        };
        let owner_tx = tx.clone();
        if request.progress() {
            // Publish the ID before starting work, independently of phase timers.
            tx.try_send(Ok(progress::Reporter::new(
                true,
                crate::hosted::lease_vcpus(&request),
            )
            .with_memory_mib(request.memory_mib)
            .with_job_id(id)
            .initial()))
                .map_err(io::Error::other)?;
        }
        let motor = self.clone();
        let producer = tokio::spawn(async move {
            let _submission = submission;
            if !request.ignored_files.is_empty() && !motor.config.allow_named_ignored_files {
                if let Err(error) = motor
                    .refused(
                        id,
                        RefusalReason::NamedIgnoredFilesDisabled,
                        None,
                        None,
                        &tx,
                    )
                    .await
                {
                    let _ = tx.send(Err(error)).await;
                }
                return;
            }
            if let Some(detail) = memory_refusal {
                if let Err(error) = motor
                    .refused(id, RefusalReason::RequestRejected, None, Some(detail), &tx)
                    .await
                {
                    let _ = tx.send(Err(error)).await;
                }
                return;
            }
            if let Some(message) = wsl_refusal {
                let result = motor
                    .refused(
                        id,
                        RefusalReason::WorkspaceKeyRejected,
                        None,
                        Some(message),
                        &tx,
                    )
                    .await;
                if let Err(error) = result {
                    let _ = tx.send(Err(error)).await;
                }
                return;
            }
            if let Some((reason, detail)) = fleet_refusal {
                if let Err(error) = motor.refused(id, reason, None, Some(detail), &tx).await {
                    let _ = tx.send(Err(error)).await;
                }
                return;
            }
            let result = motor
                .run_job_boxed(
                    id,
                    (request, returns, caller),
                    env_not_forwarded,
                    (wait, None),
                    &tx,
                    rx.clone(),
                )
                .await;
            if let Err(e) = motor.recover_cut_uploads(id, result, &tx, rx).await {
                let _ = tx
                    .send(Err(io::Error::other(format!(
                        "job_id={id}: {e}; query exec.status or exec.attach by job_id"
                    ))))
                    .await;
            }
        });
        if let Some(owner) = owner {
            self.collect_hosted_result(id, owner, owner_tx, records.unwrap(), producer);
        }
        Ok(stream)
    }
    pub fn attach(&self, request: AttachRequest) -> io::Result<JobStream> {
        self.attach_with_progress(request, None)
    }
    /// `opted_in` says whether this caller asked for progress, when its request
    /// can say so.
    fn attach_with_progress(
        &self,
        request: AttachRequest,
        opted_in: Option<bool>,
    ) -> io::Result<JobStream> {
        let id = request.job_id;
        let job = self.storage.job(id);
        Self::check_followup_route(job.as_ref())?;
        self.storage.retain_job(id, None)?;
        if self.hosted_state(id).is_none()
            && job.is_none_or(|job| {
                job.local_terminal.is_none()
                    || job.runner_instance.is_some()
                    || job.hosted.is_some()
            })
        {
            self.connector_for_job(id)?;
        }
        let (mut stream, tx, rx) = self.stream(id);
        let mut awaits_copy = self.announce_inputs_captured(id, opted_in, &tx);
        if self.hosted_state(id).is_some_and(|state| {
            state.run_sent() || self.hosted_results.lock().unwrap().contains_key(&id)
        }) {
            let completed = self
                .storage
                .job(id)
                .filter(|job| job.hosted_complete())
                // Health retirement and synthesized cancellation summaries
                // already report that the result never arrived. These unknown
                // outcomes cannot hide a clean success or require a new owner.
                .filter(|job| {
                    job.health_retired()
                        || job
                            .hosted_route()
                            .is_some_and(|state| !state.needs_output_replay(request.from_seq))
                })
                .and_then(|job| job.hosted_route())
                .and_then(|state| state.terminal);
            if let Some(terminal) = completed {
                tokio::spawn(async move {
                    let _ = emit(&tx, StreamRecord::Terminal(terminal)).await;
                });
            } else {
                let owner = self.ensure_hosted_result_at(id, request.from_seq);
                let audience = Audience::Attached { awaits_copy };
                let owner = self.subscribe_hosted_result(id, owner, request.from_seq, audience, tx);
                stream.wake = owner.wake.clone();
            }
            return Ok(stream);
        }
        let motor = self.clone();
        tokio::spawn(async move {
            if !motor.wait_for_submission(id, &tx).await {
                return;
            }
            if awaits_copy {
                awaits_copy = motor.announce_inputs_captured(id, opted_in, &tx);
            }
            if motor.hosted_state(id).is_some_and(|state| state.run_sent()) {
                let owner = motor.ensure_hosted_result(id, None);
                let audience = Audience::Attached { awaits_copy };
                let owner = motor.subscribe_hosted_result(
                    id,
                    owner,
                    request.from_seq,
                    audience,
                    tx.clone(),
                );
                owner.forward_wake(rx, &tx).await;
                return;
            }
            let result = if let Some(t) = motor.storage.job(id).and_then(|j| j.local_terminal) {
                emit(&tx, StreamRecord::Terminal(t)).await
            } else {
                motor.follow(id, request.from_seq, None, &tx, rx).await
            };
            if let Err(e) = result {
                let _ = tx
                    .send(Err(io::Error::other(format!(
                        "job_id={id}: {e}; query exec.status or exec.attach by job_id"
                    ))))
                    .await;
            }
        });
        Ok(stream)
    }
    fn submission(&self, id: Uuid) -> Submission {
        let (ready, _) = watch::channel(());
        self.submissions.lock().unwrap().insert(
            id,
            SubmissionSignals {
                ready,
                resuming: None,
            },
        );
        Submission {
            motor: self.clone(),
            id,
        }
    }
    fn submission_ready(&self, id: Uuid) {
        self.submissions.lock().unwrap().remove(&id);
    }
    async fn wait_for_submission(
        &self,
        id: Uuid,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> bool {
        let ready = self
            .submissions
            .lock()
            .unwrap()
            .get(&id)
            .map(|s| s.ready.subscribe());
        if let Some(mut ready) = ready {
            tokio::select! {
                _ = ready.changed() => {},
                _ = tx.closed() => return false,
            }
        }
        true
    }
    fn stream(
        &self,
        id: Uuid,
    ) -> (
        JobStream,
        mpsc::Sender<io::Result<StreamRecord>>,
        watch::Receiver<bool>,
    ) {
        let (tx, records) = mpsc::channel(32);
        let (wake, rx) = watch::channel(false);
        (
            JobStream {
                job_id: id,
                records,
                storage: self.storage.clone(),
                wake,
                _lease: self.storage.lease_job(id),
            },
            tx,
            rx,
        )
    }
    async fn refused(
        &self,
        id: Uuid,
        reason: RefusalReason,
        hash: Option<String>,
        detail: Option<String>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<()> {
        self.refused_with_retry(id, reason, hash, detail, None, tx)
            .await
    }
    async fn refused_with_retry(
        &self,
        id: Uuid,
        reason: RefusalReason,
        hash: Option<String>,
        detail: Option<String>,
        retry_after_ms: Option<u64>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<()> {
        let mut terminal = TerminalRecord::new(id, Outcome::RefusedBeforeStart { reason }, 0, 0, 0)
            .with_ran(Ran::None);
        terminal.retry_after_ms = retry_after_ms;
        terminal.refusal_detail = detail;
        if let Some(hash) = hash {
            terminal = terminal.with_tree_hash(hash);
        }
        // A submission can be refused in many places. Without the box, each takes
        // the size of this future on the stack while the job runs.
        let refused: JobFuture<'_> = Box::pin(self.refused_terminal(terminal, None, None, tx));
        refused.await
    }
    async fn refused_terminal(
        &self,
        mut terminal: TerminalRecord,
        runner_code: Option<String>,
        admission_binding: Option<crate::hosted::AdmissionBinding>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<()> {
        let id = terminal.job_id;
        let reason = &terminal.outcome;
        let detail = terminal.refusal_detail.take();
        if self.hosted_state(id).is_some() {
            tracing::warn!(job_id = %id, step = "refused_before_start", ?reason,
                cause = detail.as_deref().unwrap_or("no refusal detail"), "hosted job stopped");
        }
        if let (Some(binding), Some(code)) = (admission_binding, runner_code.as_deref()) {
            terminal.refusal_detail = detail.map(bounded_detail);
            if let Some(state) = self
                .hosted_state(id)
                .filter(|route| binding.matches(id, route))
            {
                if self
                    .hosted_client(state)
                    .release_refused_run(&binding, &terminal, code, &self.storage)
                    .await?
                {
                    return emit(tx, StreamRecord::Terminal(terminal)).await;
                }
            }
            let (_, wake) = watch::channel(false);
            return self.follow(id, 0, None, tx, wake).await;
        }
        let runner_refusal = runner_code.is_some();
        let detail = if self.hosted_state(id).is_some() {
            if let Some(state) = self.hosted_state(id).filter(|s| s.booked_or_attempted()) {
                let boat = state.placement.as_ref().is_some_and(|p| p.is_overflow());
                // This refuses a hosted job before or after its Run frame. Before
                // the Run frame reaches a runner the job cannot have started, so
                // neither a lost sandbox nor an admitted lease may turn the
                // refusal into an unknown outcome or a reattach.
                if boat
                    && self
                        .hosted_client(state.clone())
                        .finish(id, Some(&terminal), &self.storage)
                        .await?
                    && state.run_sent()
                {
                    return self.lost_sandbox(id, tx).await;
                }
                if !boat {
                    let released = self
                        .hosted_client(state.clone())
                        .release_stored(id, &self.storage)
                        .await;
                    tracing::info!(job_id = %id, result = released.err().map_or("released", |e| e.code()),
                        run_sent = state.run_sent(), "hosted release");
                    if released == Err(crate::hosted::Error::Admitted) {
                        if state.run_sent()
                            || (!state.capacity_routed() && state.placement.is_some())
                        {
                            let (_, wake) = watch::channel(false);
                            return self.follow(id, 0, None, tx, wake).await;
                        }
                        // Boat jobs are admitted at booking, so job_admitted
                        // with no recorded placement and no Run frame sent is a
                        // Boat booking whose lease reply ck-motor never
                        // accepted. Nothing ran: settle it and refuse.
                        if !state.repository_routed {
                            self.hosted_client(state)
                                .finish_never_ran(id, &self.storage)
                                .await?;
                        }
                    }
                }
            }
            // Validation details may append field diagnostics after a semicolon;
            // keep the stored refusal code separate from that explanation.
            let code = runner_code.unwrap_or_else(|| {
                detail
                    .as_deref()
                    .filter(|d| {
                        d.starts_with("hosted_")
                            || d.starts_with("return_paths_")
                            || d.starts_with("return_chunked_")
                            || d.starts_with("lease_mismatch")
                    })
                    .and_then(|d| d.split([':', ';']).next())
                    .unwrap_or("hosted_request_rejected")
                    .to_string()
            });
            self.storage.hosted_update(id, |state| {
                state.hosted_no_fallback = true;
                state.hosted_code = Some(code.clone());
            })?;
            let local_path_refusal = matches!(
                terminal.outcome,
                Outcome::RefusedBeforeStart {
                    reason: RefusalReason::WorkspaceKeyRejected
                }
            ) && self
                .hosted_state(id)
                .is_some_and(|state| !state.booked_or_attempted());
            if runner_refusal {
                // The typed runner reason supplies the diagnostic code; its
                // explanation is not a lease-validation error or a code source.
                detail
            } else {
                Some(match detail {
                    Some(d) if d.starts_with(&code) || local_path_refusal => d,
                    other => format!("{code}: {}", other.as_deref().unwrap_or("request refused")),
                })
            }
        } else {
            detail
        };
        let detail = if self
            .hosted_state(id)
            .is_some_and(|s| s.repository_routed && !s.run_sent())
        {
            Some(format!(
                "hosted pinned placement: {}",
                detail.as_deref().unwrap_or("request refused")
            ))
        } else {
            detail
        };
        if let Some(detail) = detail {
            terminal = terminal.with_refusal_detail(bounded_detail(detail));
        }
        if self.hosted_state(id).is_some_and(|s| {
            !s.run_sent() && !s.lease_attempted && s.placement.is_none() && s.retry_iat.is_none()
        }) {
            // A re-book may exhaust the queue before its first HTTP request.
            // There is no active booking to settle; retired IDs have their own
            // durable release owner and must not keep this terminal pending.
            self.storage.hosted_update(id, |s| {
                s.finish_done = true;
                s.billing = crate::BillingStatus::Unavailable;
                s.terminal = Some(terminal.clone());
            })?;
        }
        self.storage.local_terminal(terminal.clone())?;
        emit(tx, StreamRecord::Terminal(terminal)).await
    }
    #[cfg(test)]
    async fn run_job(
        &self,
        id: Uuid,
        (request, returns): (RunRequest, crate::ReturnOptions),
        env_not_forwarded: Vec<String>,
        wait: u64,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
    ) -> io::Result<()> {
        self.run_job_for_caller(
            id,
            (request, returns, "direct".into()),
            env_not_forwarded,
            (wait, None),
            tx,
            wake,
        )
        .await
    }
    async fn run_job_for_caller(
        &self,
        id: Uuid,
        submission: (RunRequest, crate::ReturnOptions, String),
        env_not_forwarded: Vec<String>,
        budget: (u64, Option<restart::Restored>),
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let progress = progress::Reporter::new(
            submission.0.progress(),
            crate::hosted::lease_vcpus(&submission.0),
        )
        .with_memory_mib(submission.0.memory_mib)
        .with_platform(submission.0.platform.as_ref())
        .with_job_id(id)
        .with_inputs_captured_at_ms(self.storage.inputs_captured(id).map(|c| c.at_ms));
        let _health = self.observe_health_submission(
            id,
            submission.0.platform.clone().unwrap_or(Platform::Linux),
            progress.clone(),
        );
        // Legacy streams keep their original delivery path and never see progress.
        if !progress.enabled() {
            return self
                .run_job_with_progress(
                    id,
                    submission,
                    env_not_forwarded,
                    budget,
                    tx,
                    wake,
                    &progress,
                )
                .await;
        }
        let (records, receive) = mpsc::channel(32);
        progress
            .forward(
                self.run_job_with_progress(
                    id,
                    submission,
                    env_not_forwarded,
                    budget,
                    &records,
                    wake,
                    &progress,
                ),
                receive,
                tx,
            )
            .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn run_job_with_progress(
        &self,
        id: Uuid,
        submission: (RunRequest, crate::ReturnOptions, String),
        env_not_forwarded: Vec<String>,
        (wait, restored): (u64, Option<restart::Restored>),
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
        progress: &progress::Reporter,
    ) -> io::Result<()> {
        let (request, returns, caller) = submission;
        let resume_placement = restored.as_ref().map(|saved| saved.placement);
        let hosted = self.hosted_state(id).is_some();
        if let Err(code) = CALLER.validate_returns(
            &request.workspace_key,
            &returns.return_paths,
            returns.return_max_bytes,
            returns.return_chunked,
        ) {
            return self
                .refused(
                    id,
                    RefusalReason::RequestRejected,
                    None,
                    Some(code.into()),
                    tx,
                )
                .await;
        }
        if hosted {
            if let Err(error) = crate::hosted::validate(&request) {
                return self
                    .refused(id, error.reason(), None, Some(error.detail()), tx)
                    .await;
            }
        }
        let fixed_vm = crate::hosted::fixed_vm(request.platform.as_ref());
        if !(matches!(request.platform, None | Some(Platform::Linux)) || hosted && fixed_vm) {
            let error = self.config.direct_platform_error(request.platform.as_ref());
            return self
                .refused(
                    id,
                    RefusalReason::PlatformUnsupported,
                    None,
                    Some(error.to_string()),
                    tx,
                )
                .await;
        }
        let network_refusal = request.network.as_ref().and_then(|network| {
            if fixed_vm {
                // Turning on network routing doesn't give these VMs network.
                Some(crate::setting_refusals::NETWORK_UNAVAILABLE.into())
            } else if !self.config.network_routing {
                Some(crate::setting_refusals::network_routing_off())
            } else if *network != Network::Outbound {
                Some("unknown job network mode".into())
            } else {
                None
            }
        });
        if let Some(detail) = network_refusal {
            return self
                .refused(
                    id,
                    RefusalReason::NetworkUnsupported,
                    None,
                    Some(detail),
                    tx,
                )
                .await;
        }
        let snapshots = match restored.and_then(|saved| saved.snapshots) {
            Some(snapshots) => snapshots,
            None => match self.capture_for_run(id, &request, tx, progress).await? {
                Some(snapshots) => snapshots,
                None => return Ok(()),
            },
        };
        self.run_snapshot_for_caller(
            id,
            (request, returns),
            env_not_forwarded,
            wait,
            resume_placement,
            Arc::new(snapshots),
            tx,
            wake,
            &caller,
            progress,
        )
        .await
        .inspect_err(|error| {
            // A cut upload can still go back to the queue; it logs its own line.
            if restart::cut_upload(error).is_none() {
                self.log_hosted_failure(id, "run_snapshot", error);
            }
        })
        .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    async fn run_snapshot(
        &self,
        id: Uuid,
        submission: (RunRequest, crate::ReturnOptions),
        env_not_forwarded: Vec<String>,
        wait: u64,
        snapshots: Arc<Snapshots>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
    ) -> io::Result<bool> {
        self.run_snapshot_for_caller(
            id,
            submission,
            env_not_forwarded,
            wait,
            None,
            snapshots,
            tx,
            wake,
            "direct",
            &progress::Reporter::new(false, 2),
        )
        .await
    }

    fn can_rebook_after_draining(&self, id: Uuid, budget: Option<QueueBudget>) -> bool {
        budget.is_some_and(|budget| !budget.is_spent())
            && self.storage.job(id).is_some_and(|job| {
                job.local_terminal.is_none()
                    && job.remote_terminal.is_none()
                    && job
                        .submission
                        .as_ref()
                        .is_none_or(|record| record.accepted.is_none())
                    && job.hosted_route_ref().is_some_and(|state| {
                        !state.hosted_test
                            && !state.boat_only
                            && state.terminal.is_none()
                            // Only submissions with a caller-provided key save
                            // an acceptance receipt. A prior upload rebook also
                            // proves the runner accepted the job.
                            && state.upload_rebooks.unwrap_or_default() == 0
                    })
            })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_snapshot_for_caller(
        &self,
        id: Uuid,
        submission: (RunRequest, crate::ReturnOptions),
        env_not_forwarded: Vec<String>,
        wait: u64,
        resume_placement: Option<restart::PlacementBudget>,
        snapshots: Arc<Snapshots>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
        caller: &str,
        progress: &progress::Reporter,
    ) -> io::Result<bool> {
        let (mut request, returns) = submission;
        let mut try_recovery_probe = resume_placement.is_some_and(|saved| saved.probe);
        // Routing back to the build server can change the stored queue budget.
        // Use the remaining budget saved with that routing decision.
        let wait = match self.storage.job(id) {
            Some(job)
                if job.routed_direct_reason.is_some() || job.build_server_job_id.is_some() =>
            {
                job.queue_wait_limit_s
            }
            _ => wait,
        };
        let hosted = self.hosted_state(id).is_some();
        let fixed_vm = crate::hosted::fixed_vm(request.platform.as_ref());
        let build_server_id = self.build_server_id(id);
        let resubmitted = self
            .storage
            .job(id)
            .is_some_and(|job| job.build_server_job_id.is_some());
        let connector = if hosted {
            None
        } else {
            Some(self.connector_for_job(id)?)
        };
        let mut caller_placement = None;
        // A fresh broker booking still belongs to the same submission.
        let mut budget = resume_placement.map(|saved| saved.budget);
        // The runner's retry hint applies to the next live booking. Recovery
        // uses the same saved queue budget and default delay as a full runner.
        let mut draining_retry_after_ms = None;
        // The packed files, with the server's answer that they were packed for.
        let mut packed = None;
        let mut packed_too_long = 0;
        let (admission, channel, upload, admission_binding) = loop {
            let state = self.hosted_state(id);
            let runner_full_rebook = state.as_ref().is_some_and(|s| s.runner_full_rebook);
            let client = state.map(|state| {
                self.hosted_client(state)
                    .with_progress(progress.clone())
                    .with_draining_retry_after(draining_retry_after_ms.take())
                    .with_captured_paths(snapshots.paths.clone())
                    .with_cancellation(id, self.storage.clone(), wake.clone())
            });
            let mut registered_host = false;
            let mut first_party_binding = None;
            // Without a lease nothing limits the time until Run.
            let mut time_to_wait = Duration::from_secs(60 * 60);
            let mut time_to_run = time_to_wait;
            let opened = if let Some(client) = &client {
                match client
                    .run_for_caller(
                        id,
                        &request,
                        &self.storage,
                        caller,
                        &mut budget,
                        std::mem::take(&mut try_recovery_probe),
                    )
                    .await
                {
                    Err(crate::hosted::Error::Shutdown) => {
                        return Err(io::Error::other("hosted booking stopped during shutdown"));
                    }
                    Ok((channel, lease)) => {
                        time_to_wait = crate::hosted::time_to_wait(&lease);
                        time_to_run = crate::hosted::time_to_run(&lease);
                        registered_host = !lease.is_overflow();
                        let job = self.storage.job(id);
                        caller_placement =
                            if job.as_ref().is_some_and(|job| job.hides_hosted_names()) {
                                Some(cortexkit_exec_remote_types::Placement::new(
                                    crate::hosted::placement::FIRST_PARTY,
                                ))
                            } else {
                                lease.caller_placement()
                            };
                        if registered_host {
                            let prior = job
                                .filter(|j| {
                                    j.hosted_route_ref().is_some_and(|r| {
                                        !r.run_sent() && r.upload_rebooks.unwrap_or(0) > 0
                                    })
                                })
                                .and_then(|j| j.submission?.accepted);
                            first_party_binding =
                                Uuid::parse_str(&lease.job_id).ok().map(|runner| {
                                    crate::hosted::AdmissionBinding::from_lease(
                                        runner, &lease, prior,
                                    )
                                });
                        }
                        request.timeout = Some(lease.max_s);
                        request.weight_hint = Some(crate::hosted::lease_vcpus(&request));
                        Ok(channel)
                    }
                    Err(error) => {
                        if self.pending(id)
                            && self.hosted_state(id).is_some_and(|state| !state.run_sent())
                        {
                            return self.cancel_hosted_before_run(id, tx).await.map(|_| false);
                        }
                        // A retry after an interrupted upload also spends the
                        // original queue budget, even in a fresh process.
                        if resume_placement.is_some_and(|saved| !saved.only_waiting)
                            && budget.is_some_and(|budget| budget.is_spent())
                        {
                            return self
                                .restart_wait_expired(
                                    id,
                                    client.queue_wait_expiry_detail(Some(error)),
                                    tx,
                                )
                                .await
                                .map(|_| false);
                        }
                        match error {
                            crate::hosted::Error::Admitted
                                if !self
                                    .hosted_state(id)
                                    .is_some_and(|s| s.capacity_routed() && !s.run_sent()) =>
                            {
                                return self.follow_inner(id, 0, None, tx, wake).await
                            }
                            crate::hosted::Error::SandboxLost
                                if !self
                                    .hosted_state(id)
                                    .is_some_and(|s| s.capacity_routed() && !s.run_sent()) =>
                            {
                                return self.lost_sandbox(id, tx).await.map(|_| false)
                            }
                            error => {
                                // A direct hosted test exists to show what the
                                // broker answered, so name its error code too.
                                let detail = if self.hosted_state(id).is_some_and(|s| s.boat_only)
                                    && matches!(error, crate::hosted::Error::NoHostFits(..))
                                {
                                    let crate::hosted::Error::NoHostFits(vcpus, memory, _) = error
                                    else {
                                        unreachable!()
                                    };
                                    format!("{}: broker refused the Boat-only lease; max_vcpus={}, max_mem_mib={}",
                                        error.code(), vcpus.map_or("unknown".into(), |v| v.to_string()),
                                        memory.map_or("unknown".into(), |v| v.to_string()))
                                } else if self.hosted_state(id).is_some_and(|s| s.hosted_test) {
                                    error.detail_with_broker_code(client.broker_code().as_deref())
                                } else {
                                    error.detail()
                                };
                                let detail = client.refusal_detail(error, detail);
                                Err((
                                    client.refusal_reason(error),
                                    Some(detail),
                                    error.retry_after_ms(),
                                ))
                            }
                        }
                    }
                }
            } else {
                progress.phase(ProgressPhase::Connect);
                let connector = connector.as_ref().unwrap();
                Channel::open(
                    connector,
                    build_server_id,
                    connector.handshake_context("direct_placement"),
                )
                .await
                .map_err(|reason| (reason, None, None))
            };
            let mut channel = match opened {
                Ok(c) => c,
                Err((reason, detail, retry_after_ms)) => {
                    return self
                        .refused_with_retry(
                            id,
                            reason,
                            Some(snapshots.main.tree_hash.clone()),
                            detail,
                            retry_after_ms,
                            tx,
                        )
                        .await
                        .map(|_| false);
                }
            };
            let connected = tokio::time::Instant::now();
            // Bundle bytes move only after Accepted. Preparing local manifests
            // is not an upload phase and must not extend the connect phase.
            progress.clear();
            if let Err(error) = snapshots.validate_sibling_paths(channel.sibling_paths) {
                return self
                    .refused(
                        id,
                        RefusalReason::WorkspaceKeyRejected,
                        Some(snapshots.main.tree_hash.clone()),
                        Some(error.to_string()),
                        tx,
                    )
                    .await
                    .map(|_| false);
            }
            let mut cap_request = request.clone();
            cap_request.return_chunked = returns.return_chunked;
            cap_request.return_max_bytes = Some(returns.return_max_bytes);
            if let Err(detail) =
                motor_protocol::check_return_cap(&cap_request, channel.return_chunked_max_bytes)
            {
                return self
                    .refused(
                        id,
                        RefusalReason::RequestRejected,
                        Some(snapshots.main.tree_hash.clone()),
                        Some(serde_json::to_string(&detail).map_err(io::Error::other)?),
                        tx,
                    )
                    .await
                    .map(|_| false);
            }
            if !returns.return_paths.is_empty() && !channel.return_paths {
                return self
                    .refused(
                        id,
                        RefusalReason::RequestRejected,
                        Some(snapshots.main.tree_hash.clone()),
                        Some("return_paths_unsupported".into()),
                        tx,
                    )
                    .await
                    .map(|_| false);
            }
            // Direct CLI callers can consume either return format. Negotiate
            // before sending Run, without resubmitting a command that ran.
            let mut returns = returns.clone();
            if returns.return_chunked
                && returns.return_max_bytes <= motor_protocol::RETURN_CHUNKED_MAX_BYTES_CAP
                && !channel.return_chunked
                && self
                    .storage
                    .job(id)
                    .is_some_and(|job| job.direct_secret_hash.is_some())
            {
                returns.return_chunked = false;
                returns.return_max_bytes = returns
                    .return_max_bytes
                    .min(motor_protocol::RETURN_MAX_BYTES);
            }
            // A runner from before chunked returned files would ignore
            // Run.return_chunked and refuse its larger cap, or send one
            // return_result the caller did not ask for. Refuse first instead.
            if returns.return_chunked && !returns.return_paths.is_empty() && !channel.return_chunked
            {
                return self
                    .refused(
                        id,
                        RefusalReason::RequestRejected,
                        Some(snapshots.main.tree_hash.clone()),
                        Some("return_chunked_unsupported".into()),
                        tx,
                    )
                    .await
                    .map(|_| false);
            }
            let required_platform = if request.platform == Some(Platform::Windows) {
                "windows"
            } else {
                "macos"
            };
            if fixed_vm
                && !channel
                    .platforms
                    .iter()
                    .any(|platform| platform == required_platform)
            {
                return self
                    .refused(
                        id,
                        RefusalReason::PlatformUnsupported,
                        Some(snapshots.main.tree_hash.clone()),
                        Some(format!("requested platform {required_platform} is not listed in the runner hello")),
                        tx,
                    )
                    .await
                    .map(|_| false);
            }
            let captured = snapshots.clone();
            let previous = self.storage.previous(&request.workspace_key);
            let candidates = tokio::task::spawn_blocking(move || captured.candidates(&previous))
                .await
                .map_err(io::Error::other)?;
            let held = match self
                .have(
                    &mut channel,
                    candidates,
                    snapshots.git_dependencies.keys().cloned().collect(),
                    id,
                    UnreachableStep::HaveExchange,
                )
                .await
            {
                Ok(h) => h,
                Err(_)
                    if self
                        .hosted_state(id)
                        .and_then(|s| s.placement)
                        .is_some_and(|p| p.is_overflow()) =>
                {
                    drop(channel);
                    return self.follow_inner(id, 0, None, tx, wake).await;
                }
                Err(_)
                    if hosted
                        && self
                            .hosted_state(id)
                            .is_some_and(|s| s.placement_attempts < 3) =>
                {
                    drop(channel);
                    continue;
                }
                Err(_) => {
                    return self
                        .refused(
                            id,
                            RefusalReason::Unreachable,
                            Some(snapshots.main.tree_hash.clone()),
                            hosted.then(|| "hosted_connect_failed".into()),
                            tx,
                        )
                        .await
                        .map(|_| false);
                }
            };
            let hash = snapshots.main.tree_hash.clone();
            let transfer_snapshots = snapshots.clone();
            let network = request.network == Some(Network::Outbound);
            let git_dependency_cache = self.git_dependency_cache.clone();
            let dependency_deltas = channel.dependency_deltas;
            let packing = self.packing.clone();
            let ended = self.cancelled_or_stopping(id, wake.clone());
            let runtime = tokio::runtime::Handle::current();
            let patience = connected + time_to_wait;
            let packed_for = (held.clone(), dependency_deltas);
            let bundles = match packed.take().filter(|(for_, _)| *for_ == packed_for) {
                Some((_, bundles)) => Ok(bundles),
                None => tokio::task::spawn_blocking(move || {
                    packing.run(patience, runtime, ended, || {
                        transfer_snapshots.transfer_bundles(
                            id,
                            &held.0,
                            held.1.as_deref(),
                            dependency_deltas,
                            &git_dependency_cache,
                            network,
                        )
                    })
                })
                .await
                .map_err(io::Error::other)
                .and_then(|bundles| bundles),
            };
            let (bundles, git_dependencies, upload) = match bundles {
                Ok(b) => b,
                // The job stays as it is stored, and a restart goes on with it.
                Err(error) if *self.hosted_cleanup.shutdown.borrow() => return Err(error),
                // Run goes out only after this, so the job hasn't started.
                Err(_) if self.pending(id) => {
                    drop(channel);
                    return self.cancel_hosted_before_run(id, tx).await.map(|_| false);
                }
                Err(error) => {
                    self.log_hosted_failure(id, "transfer_bundles", &error);
                    let detail = error
                        .get_ref()
                        .filter(|e| {
                            e.is::<crate::git_dependency_cache::FetchFailure>()
                                || e.is::<snapshot::RepositoryMissing>()
                        })
                        .map(|failure| {
                            snapshot_refusal_detail(
                                failure.to_string(),
                                &self.spool_root,
                                request.env.values().cloned(),
                            )
                        });
                    drop(channel);
                    return self
                        .refused(id, RefusalReason::SnapshotFailed, Some(hash), detail, tx)
                        .await
                        .map(|_| false);
                }
            };
            // Packing a very large history can take longer than a server waits for
            // Run. The next server gets the files that are packed now, if it asks
            // for the same ones.
            if registered_host
                && packed_too_long < 3
                && tokio::time::Instant::now() >= connected + time_to_run
            {
                packed_too_long += 1;
                packed = Some((packed_for, (bundles, git_dependencies, upload)));
                drop(channel);
                let state = self.hosted_state(id).expect("a hosted job has a booking");
                self.hosted_client(state)
                    .rebook_after_long_packing(
                        id,
                        &self.storage,
                        budget.map(|budget| budget.saved()),
                    )
                    .map_err(|error| io::Error::other(error.detail()))?;
                continue;
            }
            // Even a job that has waited its whole limit gets the start its server
            // offers at once: it was granted this server within the limit. With a
            // limit of zero, the server's first heartbeat would withdraw it.
            let wire_wait = budget.map_or(wait, |budget| budget.left_s().max(1));
            let run = Run {
                return_chunked: returns.return_chunked && !returns.return_paths.is_empty(),
                return_paths: returns.return_paths,
                return_max_bytes: returns.return_max_bytes,
                gate_job: self.storage.job(id).is_some_and(|job| job.gate_job) && channel.gate_jobs,
                network: request.network.clone(),
                platform: if fixed_vm {
                    request.platform.clone()
                } else {
                    None
                },
                job_id: self.build_server_id(id),
                workspace_key: request.workspace_key.clone(),
                workspace_kind: Some(snapshots.workspace_kind),
                repository_root: request.repository_root.clone(),
                cwd: request.cwd.clone(),
                command: request.command.clone(),
                env: request.env.clone(),
                weight_hint: request.weight_hint,
                timeout: request.timeout,
                queue_wait_limit_s: wire_wait,
                snapshot_commit: snapshots.main.commit.clone(),
                tree_hash: if self.config.inject_tree_hash_mismatch {
                    "0".repeat(40)
                } else {
                    hash
                },
                // The wire requires this field, but no runner needs a tip.
                integration_tip: String::new(),
                siblings: snapshots.sibling_frames(),
                bundles: bundles.clone(),
                git_dependencies,
                base_commit: Some(snapshots.main.head.clone()),
            };
            if hosted && *self.hosted_cleanup.shutdown.borrow() {
                return Err(io::Error::other(
                    "hosted submission stopped during shutdown",
                ));
            }
            // A cancellation recorded while the lease was provisioning belongs to
            // the destination job too, including a newly minted resubmission ID.
            // Install the cancellation marker before Run so an empty upload cannot race it.
            let cancel_wins = resume_placement.is_some() || runner_full_rebook;
            if !cancel_wins && self.pending(id) {
                match self
                    .send_cancel(id)
                    .await
                    .inspect_err(|error| self.log_hosted_failure(id, "cancel_before_run", error))
                {
                    Ok(()) => {}
                    Err(_) if self.hosted_state(id).is_some_and(|s| s.run_proven_unsent()) => {
                        // This submission will not commit Run. Retain the result before
                        // releasing ownership so attach does not depend on the host reply.
                        let terminal = self.retain_cancelled_before_run(id)?;
                        return emit(tx, StreamRecord::Terminal(terminal))
                            .await
                            .map(|_| false);
                    }
                    Err(error) => return Err(error),
                }
            }
            if self.storage.job(id).is_some_and(|job| {
                job.local_terminal.is_some()
                    || job.hosted.is_some_and(|route| {
                        route.terminal.is_some() && !route.awaiting_cancel_terminal()
                    })
            }) {
                return Err(io::Error::other("job already terminal before Run"));
            }
            // From this point on even a failed write might have reached the runner.
            // Resubmission now requires a definitive before-start refusal; a lost
            // connection cannot prove that the command never ran.
            // A hosted Run is also fenced against shutdown, so the shutdown
            // inventory cannot miss a booking whose Run is about to be sent.
            let booking_open = if hosted {
                let open = self.hosted_cleanup.booking_open.lock().unwrap();
                if !*open {
                    return Err(io::Error::other("hosted Run stopped during shutdown"));
                }
                Some(open)
            } else {
                None
            };
            let committed = self
                .storage
                .commit_run(id, hosted, cancel_wins, run.return_chunked)
                .inspect_err(|error| self.log_hosted_failure(id, "persist_run", error))?;
            drop(booking_open);
            if !committed {
                drop(channel);
                return self.cancel_hosted_before_run(id, tx).await.map(|_| false);
            }
            let runner_id = run.job_id;
            if let Some(budget) = &mut budget {
                // A server that turns Run away kept the job waiting for room
                // until then. One that accepts it counts for itself.
                budget.run();
            }
            if let Err(error) = channel.send(Frame::Run(run)).await {
                self.log_hosted_failure(id, "run_send", &error);
                drop(channel);
                drop(snapshots);
                return self.follow_inner(id, 0, None, tx, wake).await;
            }
            if hosted {
                tracing::info!(job_id = %id, step = "run_send", cause = "Run frame written; awaiting admission", "hosted Run sent");
            }
            let admission = channel.next().await;
            // Only a refusal of this Run, before Accepted or upload, proves that
            // the booking can be released without losing a possibly running job.
            let rebook = match &admission {
                Ok(Incoming::Frame(Frame::Refusal(refusal)))
                    if registered_host
                        && refusal.job_id == Some(runner_id)
                        && refusal.transfer_id.is_none()
                        && refusal.disk_full.is_none() =>
                {
                    use crate::hosted::AdmissionRebook;
                    match refusal.reason {
                        RefusalReason::RunnerFull => Some(AdmissionRebook::Full),
                        RefusalReason::RunnerDraining
                            if !resume_placement.is_some_and(|saved| !saved.only_waiting)
                                && self.can_rebook_after_draining(id, budget) =>
                        {
                            draining_retry_after_ms = refusal.retry_after_ms;
                            Some(AdmissionRebook::Draining)
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(rebook) = rebook {
                drop(channel);
                let state = self.hosted_state(id).expect("hosted Run has a booking");
                self.hosted_client(state)
                    .rebook_after_admission_refusal(
                        id,
                        &self.storage,
                        budget.map(|budget| budget.saved()),
                        rebook,
                    )
                    .map_err(|error| io::Error::other(error.detail()))?;
                continue;
            }
            let admission_binding = first_party_binding.filter(|binding| {
                binding.runner_id == runner_id
                    && matches!(&admission, Ok(Incoming::Frame(Frame::Refusal(refusal)))
                    if refusal.job_id == Some(runner_id) && refusal.transfer_id.is_none())
            });
            break (admission, channel, upload, admission_binding);
        };
        match admission {
            Ok(Incoming::Frame(Frame::Accepted(mut accepted))) => {
                accepted.attached = false;
                if let Some(placement) = caller_placement {
                    accepted = accepted.with_placement(placement);
                }
                let mut caller_accepted = accepted
                    .clone()
                    .with_env_not_forwarded(env_not_forwarded.clone());
                caller_accepted.job_id = id;
                if request.network.is_none() {
                    caller_accepted.network = None;
                }
                self.storage.submission_accepted(id, caller_accepted)?;
                if hosted {
                    tracing::info!(job_id = %id, step = "admission", cause = "runner accepted Run", "hosted Run accepted");
                }
                // Older runners may accept the job but ignore its network request.
                // Cancel before uploading, rather than silently running it offline.
                if request.network.is_some() && accepted.network != Some(Network::Outbound) {
                    self.cancel(CancelRequest::new(id)).await?;
                    return self
                        .refused(
                            id,
                            RefusalReason::NetworkUnsupported,
                            Some(snapshots.main.tree_hash.clone()),
                            Some(
                                "runner accepted the job without granting outbound network".into(),
                            ),
                            tx,
                        )
                        .await
                        .map(|_| false);
                }
                let wrong_platform = fixed_vm && accepted.platform != request.platform;
                self.storage
                    .accepted(request.workspace_key, snapshots.commits())?;
                // A runner cannot grant network access the caller did not request.
                if request.network.is_none() {
                    accepted.network = None;
                }
                let accepted = accepted.with_env_not_forwarded(env_not_forwarded);
                let mut accepted = accepted;
                accepted.job_id = id;
                if wrong_platform {
                    self.log_hosted_failure(id, "admission", "accepted platform mismatch");
                    self.cancel(CancelRequest::new(id)).await?;
                }
                // A legacy resubmission already delivered the initial acceptance.
                if !resubmitted {
                    emit(tx, StreamRecord::Accepted(accepted))
                        .await
                        .inspect_err(|error| {
                            self.log_hosted_failure(id, "accepted_delivery", error)
                        })?;
                }
                if wrong_platform {
                    drop(channel);
                    drop(snapshots);
                    return self.follow_inner(id, 0, None, tx, wake).await;
                }
            }
            Ok(Incoming::Frame(Frame::Refusal(refusal))) => {
                log_refusal(id, &refusal);
                let (reason, detail) = runner_refusal_fields(&refusal);
                if hosted {
                    let code =
                        crate::hosted::runner_refusal_code(&reason, refusal.detail.as_deref());
                    let mut terminal =
                        TerminalRecord::new(id, Outcome::RefusedBeforeStart { reason }, 0, 0, 0)
                            .with_ran(Ran::None)
                            .with_tree_hash(snapshots.main.tree_hash.clone());
                    terminal.refusal_detail = if refusal.reason == RefusalReason::RunnerDraining {
                        refusal.detail.clone()
                    } else {
                        detail
                    };
                    terminal.retry_after_ms = refusal
                        .retry_after_ms
                        .filter(|_| refusal.reason == RefusalReason::RunnerDraining);
                    return self
                        .refused_terminal(terminal, Some(code), admission_binding, tx)
                        .await
                        .map(|_| false);
                }
                let detail = if reason == RefusalReason::RunnerFull {
                    self.with_hosted_max_vcpus(id, detail)
                } else {
                    detail
                };
                let mut terminal =
                    TerminalRecord::new(id, Outcome::RefusedBeforeStart { reason }, 0, 0, 0)
                        .with_ran(Ran::None)
                        .with_tree_hash(snapshots.main.tree_hash.clone());
                terminal.refusal_detail = detail;
                terminal.retry_after_ms = refusal.retry_after_ms;
                self.storage.local_terminal(terminal.clone())?;
                return emit(tx, StreamRecord::Terminal(terminal))
                    .await
                    .map(|_| false);
            }
            // A lost acknowledgement may hide acceptance. Inspect the submitted
            // job ID rather than resubmitting a command that might already run.
            other => {
                self.log_hosted_failure(id, "admission", incoming_cause(&other));
                drop(channel);
                drop(snapshots);
                return self.follow_inner(id, 0, None, tx, wake).await;
            }
        };
        let (uploaded, channel) = self
            .upload_submission(id, channel, &snapshots, &upload, &wake)
            .await;
        drop(snapshots);
        let Some(channel) = channel else {
            return self.follow_inner(id, 0, None, tx, wake).await;
        };
        if let Err(error) = &uploaded {
            if hosted {
                tracing::warn!(job_id = %id, step = "upload", cause = %error, "hosted job stream closed");
            }
        }
        if uploaded.is_err() {
            if hosted
                && self
                    .hosted_state(id)
                    .is_some_and(|state| state.awaiting_cancel_terminal())
            {
                // The cancel connection only acknowledged intent. The admission
                // stream may still carry the queued job's real terminal and host
                // settlement; keep draining it before resorting to reattach.
                return self.follow_inner(id, 0, Some(channel), tx, wake).await;
            }
            drop(channel);
            return self.follow_inner(id, 0, None, tx, wake).await;
        }
        // Hosted jobs and legacy resubmissions are ready to attach after upload.
        if hosted || resubmitted {
            self.submission_ready(id);
        }
        self.follow_inner(id, 0, Some(channel), tx, wake).await
    }
    async fn have(
        &self,
        channel: &mut Channel,
        repositories: Vec<RepositoryCandidates>,
        git_dependencies: Vec<String>,
        id: Uuid,
        step: UnreachableStep,
    ) -> io::Result<(
        Vec<RepositoryCandidates>,
        Option<Vec<GitDependencyCandidates>>,
    )> {
        let result = async {
            channel
                .send(Frame::Have {
                    repositories,
                    git_dependencies,
                })
                .await?;
            match channel.next().await? {
                Incoming::Frame(Frame::HaveReply {
                    repositories,
                    git_dependencies,
                }) => Ok((repositories, git_dependencies)),
                _ => Err(io::Error::other("expected have_reply")),
            }
        }
        .await;
        if let Err(error) = &result {
            self.log_hosted_failure(id, "have_exchange", error);
            record_unreachable(id, step, error);
        }
        result
    }
    async fn upload_submission(
        &self,
        id: Uuid,
        mut channel: Channel,
        snapshots: &Snapshots,
        bundles: &[BundleManifest],
        wake: &watch::Receiver<bool>,
    ) -> (io::Result<()>, Option<Channel>) {
        let mut wake = wake.clone();
        let owned_hosted = self.hosted_results.lock().unwrap().contains_key(&id);
        let result = tokio::select! {
            biased;
            _ = async {
                loop {
                    if self.pending(id) { break; }
                    if wake.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }, if owned_hosted => {
                // The host may have stopped reading at its bounded pre-boot
                // spool. Cancel cannot overtake a partial bundle frame there.
                // Release both transport halves before the owner reconnects.
                channel.close().await;
                return (Err(io::Error::other("cancel hosted upload")), None);
            },
            result = self.upload(&mut channel, snapshots, bundles, Some(id)) => result,
        };
        if owned_hosted && self.pending(id) {
            channel.close().await;
            return (Err(io::Error::other("cancel hosted upload")), None);
        }
        (result, Some(channel))
    }

    async fn upload(
        &self,
        channel: &mut Channel,
        snapshots: &Snapshots,
        bundles: &[BundleManifest],
        job: Option<Uuid>,
    ) -> io::Result<()> {
        let reporter = job.filter(|_| !bundles.is_empty()).and_then(|id| {
            self.health_progress
                .lock()
                .unwrap()
                .get(&id)
                .map(|(_, reporter)| reporter.clone())
        });
        let upload = reporter.as_ref().and_then(|reporter| {
            let total = bundles
                .iter()
                .fold(0u64, |total, bundle| total.saturating_add(bundle.length));
            reporter.upload(total)
        });
        for bundle in bundles {
            let mut file =
                tokio::fs::File::open(snapshots.spool.0.join(format!("bundle-{}", bundle.index)))
                    .await?;
            let mut offset = 0;
            let mut bytes = vec![0; UPLOAD_CHUNK_BYTES];
            loop {
                // Without a result owner, a separate cancel delivery may
                // already be in flight; keep the upload connection open to
                // drain its terminal. Owned hosted uploads yield to their sole
                // owner's connection takeover instead.
                if let Some(id) = job.filter(|id| self.pending(*id)) {
                    if self.hosted_results.lock().unwrap().contains_key(&id) {
                        return Err(io::Error::other("cancel hosted upload"));
                    }
                    let mut delay = 1;
                    while self.pending(id) {
                        if self.hosted_state(id).is_some_and(|s| {
                            s.host_deadline_s()
                                .is_some_and(|deadline| crate::hosted::now_s() >= deadline)
                        }) {
                            return Err(io::Error::other(
                                "host deadline passed during cancel upload",
                            ));
                        }
                        if self.send_cancel(id).await.is_ok() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_secs(delay)).await;
                        delay = (delay * 2).min(30);
                    }
                    return Err(io::Error::other("cancel upload"));
                }
                let n = file.read(&mut bytes).await?;
                if n == 0 {
                    break;
                }
                channel
                    .send_upload(
                        Frame::BundleChunk {
                            index: bundle.index,
                            offset,
                            data: BytePayload(bytes[..n].to_vec()),
                        },
                        |incoming| {
                            if let Some(id) = job {
                                match incoming {
                                    Incoming::Frame(Frame::Heartbeat {
                                        queue_status,
                                        setup,
                                        ..
                                    }) => self.report_heartbeat(
                                        id,
                                        queue_status.as_ref(),
                                        setup.as_ref(),
                                    ),
                                    Incoming::Frame(Frame::Started { .. }) => {
                                        self.report_queue_started(id)
                                    }
                                    _ => {}
                                }
                            }
                        },
                    )
                    .await?;
                offset += n as u64;
                if let Some(upload) = &upload {
                    upload.advance(n as u64);
                }
            }
        }
        Ok(())
    }
    /// Whether a cancel for this job is recorded and not yet acknowledged.
    pub(crate) fn pending(&self, id: Uuid) -> bool {
        self.storage.pending_cancel(id)
    }
    // `finish_hosted`, `send_cancel` and `open_job_channel_at` are awaited in many
    // places of the functions that follow a job. Without the boxes, each place takes
    // several kilobytes of those functions' stack frames, which nest.
    fn send_cancel(&self, id: Uuid) -> JobFuture<'_> {
        Box::pin(self.send_cancel_inner(id))
    }
    async fn send_cancel_inner(&self, id: Uuid) -> io::Result<()> {
        if self.hosted_state(id).is_none() {
            return self.send_cancel_once(id).await;
        }
        let mut delivery = {
            let mut deliveries = self.hosted_cancels.lock().unwrap();
            if let Some(delivery) = deliveries.get(&id) {
                delivery.clone()
            } else {
                // Recheck after joining the delivery gate: an earlier attempt
                // may already have acknowledged cancellation and settled Boat.
                if let Some(state) = self.hosted_state(id).filter(|s| {
                    s.cancel_settlement_ready()
                        || self
                            .storage
                            .job(id)
                            .is_some_and(|job| job.hosted_cancel_complete())
                }) {
                    if state.awaiting_cancel_terminal() && !state.finish_done {
                        self.storage.cancel_acknowledged(id)?;
                    } else {
                        self.storage.cancel(id, false)?;
                    }
                    return Ok(());
                }
                let (tx, rx) = watch::channel(None);
                deliveries.insert(id, rx.clone());
                let motor = self.clone();
                // Delivery outlives any one waiting caller, so detaching cannot
                // cancel the request another waiter still needs.
                tokio::spawn(async move {
                    let result =
                        tokio::time::timeout(Duration::from_secs(5), motor.send_cancel_once(id))
                            .await
                            .unwrap_or_else(|_| {
                                Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "hosted cancellation delivery timed out",
                                ))
                            })
                            .map_err(|error| (error.kind(), error.to_string()));
                    tx.send_replace(Some(result));
                    motor.hosted_cancels.lock().unwrap().remove(&id);
                });
                rx
            }
        };
        loop {
            if let Some(result) = delivery.borrow().clone() {
                return result.map_err(|(kind, message)| io::Error::new(kind, message));
            }
            delivery
                .changed()
                .await
                .map_err(|_| io::Error::other("hosted cancellation delivery stopped"))?;
        }
    }
    async fn send_cancel_once(&self, id: Uuid) -> io::Result<()> {
        let started = tokio::time::Instant::now();
        let elapsed_ms = || started.elapsed().as_millis() as u64;
        let build_server_id = self.build_server_id(id);
        let mut channel = self
            .open_job_channel(id, "job_cancel")
            .await
            .map_err(|e| io::Error::other(format!("{e:?}")))?;
        tracing::info!(job_id = %id, elapsed_ms = elapsed_ms(), "cancel connection opened");
        channel
            .send(Frame::Cancel(CancelRequest::new(build_server_id)))
            .await?;
        tracing::info!(job_id = %id, elapsed_ms = elapsed_ms(), "cancel frame sent to runner");
        match channel.next().await? {
            Incoming::Frame(Frame::CancelReply(reply)) if reply.job_id == build_server_id => {
                tracing::info!(job_id = %id, elapsed_ms = elapsed_ms(), "runner acknowledged cancel");
                let owner = self.hosted_results.lock().unwrap().get(&id).cloned();
                self.storage
                    .cancel_acknowledged_with_owner(id, owner.is_some())?;
                if let Some(owner) = owner {
                    owner.wake.send_replace(true);
                }
                Ok(())
            }
            Incoming::Frame(Frame::Refusal(refusal)) if refusal.job_id == Some(build_server_id) => {
                Err(io::Error::other(
                    refusal
                        .detail
                        .unwrap_or_else(|| "runner refused cancel".into()),
                ))
            }
            _ => Err(io::Error::other("expected cancel_reply")),
        }
    }
    /// Record that `cancel` is delivering this job's cancel itself, until the
    /// returned guard drops.
    fn deliver_cancel(&self, id: Uuid) -> CancelInFlight {
        *self
            .cancels_in_flight
            .lock()
            .unwrap()
            .entry(id)
            .or_default() += 1;
        CancelInFlight {
            cancels: self.cancels_in_flight.clone(),
            id,
        }
    }
    fn cancel_in_flight(&self, id: Uuid) -> bool {
        self.cancels_in_flight.lock().unwrap().contains_key(&id)
    }
    pub fn hosted_state(&self, id: Uuid) -> Option<crate::HostedJobState> {
        self.storage.job(id).and_then(|j| j.hosted_route())
    }
    pub(crate) fn caller_hosted_state(&self, id: Uuid) -> Option<(crate::HostedJobState, bool)> {
        let job = self.storage.job(id)?;
        Some((job.hosted_route()?, job.hides_hosted_names()))
    }
    fn log_hosted_failure(&self, id: Uuid, step: &str, cause: impl std::fmt::Display) {
        if self.hosted_state(id).is_some() {
            tracing::warn!(job_id = %id, step, cause = %cause, "hosted job stopped");
        }
    }
    /// A build-server `runner_full` refusal of a job that went there because
    /// the broker answered `no_host_fits` names the largest size each route
    /// serves: the build server's own detail, which names its limit, then
    /// `hosted max_vcpus <n>` from the broker's answer, or `unknown` when the
    /// answer named no number. The build server's part is shortened if the
    /// whole would pass the detail size limit, so the hosted figure is kept.
    /// Other jobs, including ones sent direct before any lease request, keep
    /// the build server's detail unchanged.
    fn with_hosted_max_vcpus(&self, id: Uuid, detail: Option<String>) -> Option<String> {
        let Some(max_vcpus) = self
            .storage
            .job(id)
            .and_then(|job| job.no_host_fits_max_vcpus())
        else {
            return detail;
        };
        let hosted = format!(
            "; hosted max_vcpus {}",
            max_vcpus.map_or_else(|| "unknown".to_owned(), |n| n.to_string())
        );
        let mut runner = detail.unwrap_or_else(|| "runner_full".into());
        let mut end = runner
            .len()
            .min(REFUSAL_DETAIL_MAX_BYTES.saturating_sub(hosted.len()));
        while !runner.is_char_boundary(end) {
            end -= 1;
        }
        runner.truncate(end);
        Some(runner + &hosted)
    }
    /// Resolve the runner ID for the common frame/record translation used by
    /// bounced spills, Windows retries and fresh hosted bookings alike.
    fn build_server_id(&self, id: Uuid) -> Uuid {
        self.storage.runner_id(id)
    }
    pub fn return_result(&self, id: Uuid) -> Option<ReturnResult> {
        self.storage.job(id).and_then(|j| j.return_result)
    }
    async fn open_job_channel(
        &self,
        id: Uuid,
        initiator: &'static str,
    ) -> Result<Channel, crate::hosted::Error> {
        self.open_job_channel_at(id, crate::hosted::now_s().saturating_mul(1000), initiator)
            .await
    }
    fn open_job_channel_at(
        &self,
        id: Uuid,
        now: u64,
        initiator: &'static str,
    ) -> JobFuture<'_, Result<Channel, crate::hosted::Error>> {
        Box::pin(self.open_job_channel_at_inner(id, now, initiator))
    }
    async fn open_job_channel_at_inner(
        &self,
        id: Uuid,
        now: u64,
        initiator: &'static str,
    ) -> Result<Channel, crate::hosted::Error> {
        if self.storage.job(id).is_some_and(|job| job.health_retired()) {
            return Err(crate::hosted::Error::Finished);
        }
        if let Some(state) = self.hosted_state(id) {
            // Old rows may lack the original token time. Use the same conservative
            // legacy horizon as direct health retirement rather than renew it on attach.
            let deadline = state.reattach_deadline_s().map_or_else(
                || {
                    self.storage
                        .job(id)
                        .map_or(u64::MAX, |job| health::deadline(id, &job))
                },
                |d| d.saturating_mul(1000),
            );
            let mut opened = self.hosted_client(state).attach(id, &self.storage).await;
            if matches!(
                opened,
                Err(crate::hosted::Error::Released | crate::hosted::Error::ReattachUnknown)
            ) {
                let confirmed = {
                    // A live placement owner can still send Run. Serialize its
                    // ownership check and durable confirmation with the gate
                    // held when Run is journaled, before its frame is sent.
                    let _booking_open = self.hosted_cleanup.booking_open.lock().unwrap();
                    let submissions = self.submissions.lock().unwrap();
                    if submissions.contains_key(&id)
                        && self.hosted_state(id).is_some_and(|state| !state.run_sent())
                    {
                        // Released must not reach terminal synthesis while the
                        // submission can still obtain a lease and send Run.
                        return match opened {
                            Err(crate::hosted::Error::Released) => {
                                Err(crate::hosted::Error::Provisioning(1_000))
                            }
                            other => other,
                        };
                    }
                    self.storage
                        .confirm_hosted_ended_before_run(id)
                        .map_err(|_| crate::hosted::Error::Broker)?
                };
                if confirmed {
                    // The broker can end or forget a booking before cleanup
                    // gets its reply. With no submission owner and no Run in
                    // the journal, status and attach can use the retained terminal.
                    opened = Err(crate::hosted::Error::Released);
                }
            }
            match &opened {
                Ok(_) => self.attach_accepted(id),
                Err(crate::hosted::Error::AttachAuth)
                    if now >= deadline
                        || self
                            .storage
                            .job(id)
                            .is_some_and(|job| job.hosted_complete()) =>
                {
                    self.attach_refused(id, now)
                }
                Err(_) => {}
            }
            let cause = match &opened {
                Err(crate::hosted::Error::Finished) => Some(
                    "broker reports the job finished; no result reached ck-motor",
                ),
                Err(crate::hosted::Error::AttachAuth)
                    if now >= deadline && self.is_refused_for_good(id) => Some(
                        "host refused reattach with auth past the job's deadline; no result reached ck-motor",
                    ),
                // After Run, job_unknown cannot prove how the command ended.
                // Keep the original deadline for retiring that unknown outcome.
                Err(crate::hosted::Error::ReattachUnknown)
                    if now >= deadline => Some(
                        "broker no longer knows the job past its deadline; no result reached ck-motor",
                    ),
                _ => None,
            };
            if let Some(cause) = cause {
                let owners = self.hosted_results.lock().unwrap();
                if owners.contains_key(&id) {
                    return opened;
                }
                let retired = self.storage.retire_hosted_job(
                    id,
                    cause,
                    now,
                    matches!(
                        opened,
                        Err(crate::hosted::Error::Finished | crate::hosted::Error::ReattachUnknown)
                    ),
                );
                drop(owners);
                match retired {
                    Ok(true) => {
                        tracing::warn!(job_id = %id, cause, "retired abandoned hosted job");
                        self.recover_hosted(id);
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(job_id = %id, %error, "could not retain hosted retirement")
                    }
                }
            }
            opened
        } else {
            let connector = self
                .connector_for_job(id)
                .map_err(|_| crate::hosted::Error::Connect)?;
            Channel::open(
                &connector,
                self.build_server_id(id),
                connector.handshake_context(initiator),
            )
            .await
            .map_err(|_| crate::hosted::Error::Connect)
        }
    }
    fn finish_hosted<'a>(
        &'a self,
        id: Uuid,
        unavailable: bool,
        tx: &'a mpsc::Sender<io::Result<StreamRecord>>,
    ) -> JobFuture<'a> {
        Box::pin(self.finish_hosted_inner(id, unavailable, tx))
    }
    async fn finish_hosted_inner(
        &self,
        id: Uuid,
        unavailable: bool,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<()> {
        let state = self
            .hosted_state(id)
            .ok_or_else(|| io::Error::other("missing hosted route"))?;
        if !state.run_sent() && state.finish_done {
            if let Some(terminal) = self.storage.job(id).and_then(|job| job.local_terminal) {
                // Cleanup may still hold the finish lock awaiting its release reply.
                // The retained never-started result needs no further settlement.
                return emit(tx, StreamRecord::Terminal(terminal)).await;
            }
        }
        let mut terminal = state.terminal.clone().unwrap_or_else(|| {
            let mut terminal = TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0)
                .with_ran(Ran::Unknown("maybe".into()));
            terminal.wall_ms = state.elapsed_ms();
            terminal
        });
        // Exhausting reattach attempts is not evidence that the runner stopped.
        // Attempt cancellation first, but a network failure must not leave the
        // caller without a terminal. Retain and retry unconfirmed cancellation.
        let mut cancel_unconfirmed = false;
        let host_expired = state.run_sent()
            && crate::hosted::now_s().saturating_mul(1000) >= self.hosted_result_deadline(id)?;
        if host_expired && matches!(terminal.outcome, Outcome::OutcomeUnknown) {
            self.storage.cancel(id, false)?;
        }
        if matches!(terminal.outcome, Outcome::OutcomeUnknown)
            && !state.has_real_terminal()
            && state.run_sent()
            && !state.cancel_settlement_ready()
            && !host_expired
            && !*self.hosted_cleanup.shutdown.borrow()
            && state.hosted_code.as_deref() != Some("hosted_sandbox_lost")
            && (self.pending(id)
                || (state.billing != crate::BillingStatus::Available
                    && !state.finish_done
                    && self
                        .storage
                        .job(id)
                        .is_none_or(|job| job.terminal_observed_at_ms.is_none())))
        {
            self.storage.cancel(id, true)?;
            if let Err(error) = self.send_cancel(id).await {
                self.log_hosted_failure(id, "cancel", error);
                cancel_unconfirmed = true;
                let detail = "hosted_cancel_unconfirmed: runner cancellation was not acknowledged; cancellation intent retained for retry";
                terminal.refusal_detail =
                    Some(bounded_detail(match terminal.refusal_detail.take() {
                        Some(cause) if cause.starts_with("hosted_cancel_unconfirmed:") => cause,
                        Some(cause) => format!("{detail}; {cause}"),
                        None => detail.into(),
                    }));
            }
        }
        // Another cancel caller or cleanup task may have recorded delivery while
        // this flow was attaching. Share its terminal without claiming a second
        // failed delivery after the booking has already been settled.
        if let Some(recorded) = self.hosted_state(id) {
            if recorded.cancel_settlement_ready() || recorded.has_real_terminal() {
                if let Some(terminal_record) = recorded.terminal {
                    terminal = terminal_record;
                    cancel_unconfirmed = false;
                }
            }
        }
        // Settling a Boat booking makes its runner impossible to reattach.
        // Leave it available for cancellation retries until one is acknowledged.
        if !cancel_unconfirmed
            && self
                .hosted_client(self.hosted_state(id).unwrap())
                .finish(id, Some(&terminal), &self.storage)
                .await?
            && matches!(terminal.outcome, Outcome::OutcomeUnknown)
            && !state.has_real_terminal()
        {
            terminal = Self::sandbox_lost_terminal(id, &state);
        }
        if matches!(terminal.outcome, Outcome::OutcomeUnknown) {
            // Every route to an unknown outcome logs here: the terminal's
            // detail when it has one, otherwise whether a terminal was
            // recorded at all (motor-runner sends none with its own unknown
            // outcomes, so its terminal arrives without a detail).
            let cause = terminal
                .refusal_detail
                .as_deref()
                .unwrap_or(if state.terminal.is_some() {
                    "terminal recorded without a detail"
                } else {
                    "no terminal received from the hosted runner"
                });
            tracing::warn!(job_id = %id, step = "finish", hosted_code = ?state.hosted_code,
                cause, wall_ms = terminal.wall_ms, "hosted job outcome unknown");
        }
        if unavailable || host_expired {
            self.storage.hosted_update(id, |s| {
                if s.billing != crate::BillingStatus::Available {
                    s.billing = crate::BillingStatus::Unavailable;
                }
            })?;
        }
        self.storage.hosted_update(id, |s| {
            // Settlement can await while a runner terminal is being received.
            // Preserve that evidence instead of restoring an older summary.
            if s.has_real_terminal() {
                terminal = s.terminal.clone().unwrap();
            } else {
                s.terminal = Some(terminal.clone());
            }
        })?;
        if self.hosted_state(id).is_some_and(|state| {
            state.finish_done
                && state
                    .placement
                    .as_ref()
                    .is_some_and(|placement| placement.is_overflow())
        }) {
            let owner = self.hosted_results.lock().unwrap().get(&id).cloned();
            if let Some(owner) = owner {
                owner.finish_boat_replay();
            }
        }
        if !cancel_unconfirmed
            && (host_expired
                || self
                    .storage
                    .job(id)
                    .is_some_and(|job| job.hosted_cancel_complete()))
        {
            self.storage.cancel(id, false)?;
        }
        self.storage
            .terminal_observed_with_host_expiry(id, host_expired)?;
        if cancel_unconfirmed {
            self.retry_cancel(id);
        }
        emit(tx, StreamRecord::Terminal(terminal)).await
    }
    fn persist_hosted_terminal(
        &self,
        id: Uuid,
        terminal: TerminalRecord,
    ) -> io::Result<TerminalRecord> {
        self.persist_hosted_terminal_with_sequence(id, terminal, None)
    }

    fn persist_hosted_terminal_with_sequence(
        &self,
        id: Uuid,
        mut terminal: TerminalRecord,
        replay_end_seq: Option<u64>,
    ) -> io::Result<TerminalRecord> {
        terminal.job_id = id;
        if !matches!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerDraining
            }
        ) {
            terminal.retry_after_ms = None;
        }
        terminal.refusal_detail = terminal.refusal_detail.map(bounded_detail);
        self.storage
            .hosted_terminal_with_sequence(id, terminal, replay_end_seq)?;
        let owner = self.hosted_results.lock().unwrap().get(&id).cloned();
        if let Some(owner) = owner {
            self.start_boat_terminal_drain(id, &owner);
        }
        self.hosted_state(id)
            .and_then(|state| state.terminal)
            .ok_or_else(|| io::Error::other("missing hosted terminal"))
    }
    async fn lost_sandbox(
        &self,
        id: Uuid,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<()> {
        let state = self
            .hosted_state(id)
            .ok_or_else(|| io::Error::other("missing hosted route"))?;
        let terminal = state
            .terminal
            .clone()
            .filter(|_| state.has_real_terminal())
            .unwrap_or_else(|| Self::sandbox_lost_terminal(id, &state));
        self.storage.hosted_update(id, |s| {
            s.hosted_code = Some("hosted_sandbox_lost".into());
            s.hosted_no_fallback = true;
        })?;
        self.hosted_client(self.hosted_state(id).unwrap())
            .finish(id, Some(&terminal), &self.storage)
            .await?;
        self.storage
            .hosted_update(id, |s| s.terminal = Some(terminal))?;
        self.finish_hosted(id, true, tx).await
    }
    fn sandbox_lost_terminal(id: Uuid, state: &crate::HostedJobState) -> TerminalRecord {
        let sandbox = state
            .placement
            .as_ref()
            .and_then(|p| p.vm.as_deref())
            .unwrap_or("unknown");
        let mut terminal = TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0)
            .with_ran(Ran::Unknown("maybe".into()))
            .with_refusal_detail(format!("hosted_sandbox_lost: {sandbox}"));
        terminal.wall_ms = state.elapsed_ms();
        terminal
    }
    async fn follow(
        &self,
        id: Uuid,
        cursor: u64,
        channel: Option<Channel>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let result = self
            .follow_inner(id, cursor, channel, tx, wake)
            .await
            .inspect_err(|error| self.log_hosted_failure(id, "follow", error))
            .map(|_| ());
        self.recover_hosted(id);
        result
    }
    async fn follow_inner(
        &self,
        id: Uuid,
        cursor: u64,
        channel: Option<Channel>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        wake: watch::Receiver<bool>,
    ) -> io::Result<bool> {
        // Box the transport loop so reconnects do not exhaust a Tokio worker stack.
        Box::pin(self.follow_attempt_inner(id, cursor, channel, tx, wake)).await
    }

    async fn follow_attempt_inner(
        &self,
        id: Uuid,
        mut cursor: u64,
        mut channel: Option<Channel>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
        mut wake: watch::Receiver<bool>,
    ) -> io::Result<bool> {
        let hosted = self.hosted_state(id).is_some();
        if self
            .storage
            .job(id)
            .is_some_and(|job| job.hosted_cancel_complete())
        {
            self.storage.cancel(id, false)?;
        }
        let owner = self.hosted_results.lock().unwrap().get(&id).cloned();
        let probe_settlement = owner
            .as_ref()
            .is_some_and(|owner| owner.take_probe_settlement());
        let mut delivery_cursor = if cursor == u64::MAX { 0 } else { cursor };
        // Frames to and from the build server carry its ID for the job; records
        // and storage keep the caller's.
        let build_server_id = self.build_server_id(id);
        let mut asked = asked_files::Asked::new(self.storage.job(id).as_ref());
        // hosted_complete ends command and billing cleanup, but first-party
        // hosts can still retain output for attach. A stored terminal summary
        // alone cannot satisfy an earlier output cursor.
        let completed_replay = self
            .storage
            .job(id)
            .is_some_and(|job| job.hosted_complete())
            && (self
                .hosted_state(id)
                .is_some_and(|state| state.needs_output_replay(cursor))
                || owner.as_ref().is_some_and(|owner| owner.has_rewind()));
        if completed_replay
            && self.hosted_state(id).is_some_and(|state| {
                state.finish_done && state.placement.as_ref().is_some_and(|p| p.is_overflow())
            })
        {
            if let Some(owner) = &owner {
                owner.take_rewind();
            }
            return self.hosted_history_expired(id, tx).await.map(|_| false);
        }
        if self
            .storage
            .job(id)
            .is_some_and(|job| job.hosted_complete())
            && owner.as_ref().is_none_or(|owner| !owner.has_rewind())
            && !completed_replay
        {
            return self.finish_hosted(id, false, tx).await.map(|_| false);
        }
        if !completed_replay
            && self.hosted_state(id).is_some_and(|state| {
                state.placement.as_ref().is_some_and(|p| p.is_overflow())
                    && (state.pending_finish.is_some()
                        || (channel.is_none()
                            && state
                                .host_deadline_s()
                                .is_some_and(|deadline| crate::hosted::now_s() >= deadline)))
            })
        {
            return self.finish_hosted(id, false, tx).await.map(|_| false);
        }
        let wait = self
            .storage
            .job(id)
            .map(|j| j.server_queue_wait_s())
            .unwrap_or(30 * 60);
        let mut backoff = 1;
        let mut withdraw_sent = false;
        let mut queue_deadline = None;
        let mut wake_open = true;
        let mut reattaches = 0;
        let mut reconnect_delay = 1;
        let mut told_of_refusal = false;
        let mut replay = finished_replay::FinishedReplay::new(cursor);
        let mut hosted_terminal_deadline = self
            .hosted_state(id)
            .filter(|state| state.awaiting_cancel_terminal())
            .map(|_| tokio::time::Instant::now() + Duration::from_secs(30));
        let mut cancel_retry_at = tokio::time::Instant::now();
        let host_deadline =
            self.hosted_state(id)
                .and_then(|s| s.host_deadline_s())
                .map(|deadline| {
                    tokio::time::Instant::now()
                        + Duration::from_secs(deadline.saturating_sub(crate::hosted::now_s()))
                });
        loop {
            if hosted_terminal_deadline.is_none()
                && self
                    .hosted_state(id)
                    .is_some_and(|state| state.awaiting_cancel_terminal())
            {
                // CancelReply can arrive on a separate delivery connection.
                // Its wake starts the same bounded real-terminal wait here.
                hosted_terminal_deadline =
                    Some(tokio::time::Instant::now() + Duration::from_secs(30));
            }
            let cancel_deadline = hosted_terminal_deadline.filter(|_| {
                self.hosted_state(id)
                    .is_some_and(|state| state.awaiting_cancel_terminal())
            });
            if cancel_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                self.storage.cancel_terminal_wait_expired(id)?;
                return self.finish_hosted(id, false, tx).await.map(|_| false);
            }
            if let Some(owner) = &owner {
                if let Some(from) = owner.take_rewind() {
                    channel = None;
                    told_of_refusal = false;
                    cursor = from;
                    delivery_cursor = from;
                    replay.rewound();
                    if !self
                        .hosted_state(id)
                        .is_some_and(|state| state.awaiting_cancel_terminal())
                    {
                        hosted_terminal_deadline = None;
                    }
                }
                owner.live(channel.is_some());
                owner.host_channel(channel.is_some());
            }
            if tx.is_closed() {
                self.log_hosted_failure(id, "follow", "caller detached");
                return Err(io::Error::other("caller detached"));
            }
            // A cancel that `cancel` is still delivering on its own connection
            // needs nothing from this stream, which keeps reading so the
            // terminal arrives without a reconnect.
            if self.pending(id)
                && self
                    .hosted_state(id)
                    .is_none_or(|state| !state.has_real_terminal())
                && (hosted || !self.cancel_in_flight(id))
                && tokio::time::Instant::now() >= cancel_retry_at
            {
                if hosted && channel.is_some() {
                    cancel_retry_at = tokio::time::Instant::now() + Duration::from_secs(2);
                    if tokio::time::timeout(
                        Duration::from_secs(5),
                        channel
                            .as_ref()
                            .unwrap()
                            .send(Frame::Cancel(CancelRequest::new(build_server_id))),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "hosted cancel write timed out",
                        ))
                    })
                    .inspect_err(|error| self.log_hosted_failure(id, "cancel", error))
                    .is_err()
                    {
                        channel = None;
                    }
                } else if !hosted {
                    tracing::info!(job_id = %id, "job stream sending pending cancel on a new connection");
                    let cancel = tokio::select! {
                        result = self.send_cancel(id) => result,
                        _ = tx.closed() => {
                            self.log_hosted_failure(id, "cancel", "caller detached");
                            return Err(io::Error::other("caller detached"));
                        },
                    };
                    if cancel.is_err() {
                        if hosted {
                            channel = None;
                        } else {
                            self.pause(backoff, &mut wake, &mut wake_open).await;
                            backoff = (backoff * 2).min(30);
                            continue;
                        }
                    }
                    drop(channel.take());
                }
            }
            if channel.is_none() {
                queue_deadline = None;
                if hosted && reattaches == 3 && owner.is_none() {
                    self.log_hosted_failure(id, "reattach", "attempt limit reached");
                    return self.finish_hosted(id, false, tx).await.map(|_| false);
                }
                if hosted {
                    if reattaches > 0 {
                        let retry_at =
                            tokio::time::Instant::now() + Duration::from_secs(reconnect_delay);
                        let retry_at =
                            cancel_deadline.map_or(retry_at, |deadline| deadline.min(retry_at));
                        tokio::select! {
                            _ = tokio::time::sleep_until(retry_at) => {},
                            changed = wake.changed(), if wake_open => {
                                if changed.is_err() { wake_open = false; }
                                continue;
                            },
                        }
                        if cancel_deadline
                            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
                        {
                            continue;
                        }
                        reconnect_delay = (reconnect_delay * 2).min(30);
                    }
                    reattaches += 1;
                }
                if let Some(owner) = &owner {
                    if self
                        .hosted_state(id)
                        .is_some_and(|state| state.terminal.is_some())
                        && owner.now_ms() >= self.hosted_result_deadline(id)?
                        && (!probe_settlement || reattaches > 1)
                        && !completed_replay
                    {
                        return self.finish_hosted(id, true, tx).await.map(|_| false);
                    }
                }
                if let Some(owner) = &owner {
                    if !self.claim_hosted_result_transport(id, owner) {
                        if let Some(terminal) =
                            self.storage.job(id).and_then(|job| job.local_terminal)
                        {
                            return emit(tx, StreamRecord::Terminal(terminal))
                                .await
                                .map(|_| false);
                        }
                        return Err(io::Error::other(
                            "hosted result owner no longer owns the transport",
                        ));
                    }
                }
                let now = owner.as_ref().map_or_else(
                    || crate::hosted::now_s().saturating_mul(1000),
                    |owner| owner.now_ms(),
                );
                #[cfg(test)]
                if let Some(owner) = &owner {
                    owner.trace_transport_for_test("channel open starting");
                }
                let opened = tokio::select! {
                    result = self.open_job_channel_at(id, now, "job_follow") => result,
                    _ = tokio::time::sleep(Duration::from_secs(60)), if completed_replay => {
                        Err(crate::hosted::Error::BrokerTransport)
                    },
                    _ = async { match cancel_deadline { Some(deadline) => tokio::time::sleep_until(deadline).await, None => std::future::pending().await } } => {
                        self.storage.cancel_terminal_wait_expired(id)?;
                        return self.finish_hosted(id, false, tx).await.map(|_| false);
                    },
                    changed = wake.changed(), if wake_open => {
                        #[cfg(test)]
                        if let Some(owner) = &owner {
                            owner.trace_transport_for_test("wake cancelled channel open");
                        }
                        if changed.is_err() { wake_open = false; }
                        continue;
                    },
                    _ = tx.closed() => {
                        self.log_hosted_failure(id, "reattach", "caller detached");
                        return Err(io::Error::other("caller detached"));
                    },
                };
                if let Some(error) = opened.as_ref().err().filter(|_| completed_replay) {
                    self.log_reattach_failure(id, error, hosted, owner.is_some(), reattaches);
                    let wanted = owner.as_ref().is_none_or(|owner| owner.has_subscribers());
                    let ended = self.hosted_state(id).and_then(|state| state.terminal);
                    let gone = self.is_refused_for_good(id);
                    let next = replay.not_opened(cursor, *error, gone, wanted, ended.as_ref());
                    if let Some(result) = self.end_replay(id, next, tx).await {
                        return result;
                    }
                    continue;
                }
                #[cfg(test)]
                if let Some(owner) = &owner {
                    owner.trace_transport_for_test("channel open completed");
                }
                if let Some(owner) = &owner {
                    owner.live(opened.is_ok());
                    owner.host_channel(opened.is_ok());
                    if let Some(from) = owner.take_rewind() {
                        cursor = from;
                    }
                    if let Err(error) = &opened {
                        self.retire_failed_hosted_result(id, *error, now)?;
                    }
                }
                if let Err(error) = &opened {
                    #[cfg(test)]
                    if let Some(owner) = &owner {
                        owner.trace_transport_for_test(error.code());
                    }
                    self.log_reattach_failure(id, error, hosted, owner.is_some(), reattaches);
                }
                if let Some(terminal) = self
                    .storage
                    .job(id)
                    .filter(|job| job.health_retired())
                    .and_then(|job| job.local_terminal)
                {
                    return emit(tx, StreamRecord::Terminal(terminal))
                        .await
                        .map(|_| false);
                }
                if !told_of_refusal && opened.is_err() && self.is_refused(id) {
                    told_of_refusal = true;
                    self.tell_terminal(id, RESULT_NOT_FETCHED, tx).await?;
                }
                if matches!(opened, Err(crate::hosted::Error::SandboxLost)) {
                    return self.lost_sandbox(id, tx).await.map(|_| false);
                }
                if let Err(
                    error @ (crate::hosted::Error::BrokerRefused
                    | crate::hosted::Error::ClientTooOld),
                ) = opened.as_ref()
                {
                    let mut terminal = TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0)
                        .with_ran(Ran::Unknown("maybe".into()))
                        .with_refusal_detail(error.detail());
                    terminal.wall_ms = self.hosted_state(id).map_or(0, |s| s.elapsed_ms());
                    self.storage.hosted_update(id, |s| {
                        s.hosted_code = Some(error.code().into());
                        s.hosted_no_fallback = true;
                        if !s.has_real_terminal() {
                            s.terminal = Some(terminal);
                            s.observed_unknown_terminal = false;
                        }
                    })?;
                    return self.finish_hosted(id, true, tx).await.map(|_| false);
                }
                if hosted
                    && matches!(
                        opened,
                        Err(crate::hosted::Error::Finished | crate::hosted::Error::Released)
                    )
                {
                    return self.finish_hosted(id, true, tx).await.map(|_| false);
                }
                if let Ok(c) = opened {
                    // A persisted cancellation may arrive while the connection
                    // opens. Send it first, unless `cancel` is delivering it.
                    if self.pending(id)
                        && self
                            .hosted_state(id)
                            .is_none_or(|state| !state.has_real_terminal())
                        && (hosted || !self.cancel_in_flight(id))
                        && tokio::time::Instant::now() >= cancel_retry_at
                    {
                        if hosted {
                            // Cancel before Attach so an unobserved interrupted
                            // upload is settled before replay can expose it.
                            channel = Some(c);
                            continue;
                        }
                        drop(c);
                        continue;
                    }
                    // Attach by the submitted ID, never resubmit Run after a
                    // broken connection. The runner returns output and the
                    // terminal outcome it retained for that ID.
                    if c.send(Frame::Attach(AttachRequest::new(build_server_id, cursor)))
                        .await
                        .inspect_err(|error| self.log_hosted_failure(id, "attach_send", error))
                        .is_ok()
                    {
                        channel = Some(c);
                        if let Some(state) = self
                            .hosted_state(id)
                            .filter(|state| state.terminal.is_some())
                        {
                            if state.awaiting_cancel_terminal() {
                                hosted_terminal_deadline.get_or_insert(
                                    tokio::time::Instant::now() + Duration::from_secs(30),
                                );
                            } else if !completed_replay {
                                hosted_terminal_deadline =
                                    Some(tokio::time::Instant::now() + Duration::from_secs(5));
                            }
                        }
                    }
                }
                if channel.is_none() {
                    if completed_replay {
                        let next = self.replay_interrupted(
                            id,
                            &mut replay,
                            cursor,
                            "the connection broke",
                            owner.as_deref(),
                        );
                        if let Some(result) = self.end_replay(id, next, tx).await {
                            return result;
                        }
                    }
                    if hosted {
                        continue;
                    }
                    self.pause(backoff, &mut wake, &mut wake_open).await;
                    backoff = (backoff * 2).min(30);
                    continue;
                }
            }
            let c = channel.as_mut().unwrap();
            let incoming = tokio::select! {
                biased;
                _ = tx.closed() => {
                    self.log_hosted_failure(id, "follow", "caller detached");
                    return Err(io::Error::other("caller detached"));
                },
                // Bound an unavailable replay by inactivity, not by total output
                // duration; the billing deadline must not cut a long replay short.
                _ = tokio::time::sleep(Duration::from_secs(60)), if completed_replay => {
                    Some(Err(io::Error::new(io::ErrorKind::TimedOut, "nothing arrived for 60 seconds")))
                },
                frame = c.next_job() => Some(frame),
                _ = async { if let Some(deadline) = host_deadline { tokio::time::sleep_until(deadline).await; } else { std::future::pending::<()>().await; } }, if owner.is_none() => {
                    self.log_hosted_failure(id, "follow", "host deadline passed without a terminal");
                    return self.finish_hosted(id, false, tx).await.map(|_| false);
                },
                _ = async { if let Some(deadline) = hosted_terminal_deadline { tokio::time::sleep_until(deadline).await; } else { std::future::pending::<()>().await; } } => {
                    if completed_replay {
                        return self.hosted_history_expired(id, tx).await.map(|_| false);
                    }
                    if self.hosted_state(id).is_some_and(|state| state.awaiting_cancel_terminal()) {
                        self.storage.cancel_terminal_wait_expired(id)?;
                        return self.finish_hosted(id, false, tx).await.map(|_| false);
                    }
                    self.log_hosted_failure(id, "hosted_terminal", "timeout waiting for settlement record");
                    let collecting_first_party_usage = owner.is_some() && self.hosted_state(id).is_some_and(|state|
                        state.has_real_terminal() && state.placement.as_ref().is_some_and(|placement| !placement.is_overflow()));
                    if !collecting_first_party_usage {
                        channel = None;
                    }
                    hosted_terminal_deadline = None; None
                },
                changed = wake.changed(), if wake_open => { if changed.is_err() { wake_open = false; } None },
                _ = async { if let Some(deadline) = queue_deadline { tokio::time::sleep_until(deadline).await; } else { std::future::pending::<()>().await; } }, if !withdraw_sent => {
                    withdraw_sent = true;
                    queue_deadline = None;
                    if c.send(Frame::Withdraw { job_id: build_server_id, reason: None, spill: false }).await.is_err() { channel = None; }
                    None
                },
            };
            let Some(incoming) = incoming else {
                continue;
            };
            match incoming {
                Ok(Incoming::Frame(Frame::Heartbeat {
                    queue_wait_ms,
                    queue_status,
                    setup,
                })) => {
                    self.report_heartbeat(id, queue_status.as_ref(), setup.as_ref());
                    if let Some(owner) = &owner {
                        owner.heartbeat(id, queue_wait_ms, queue_status);
                    }
                    queue_deadline = queue_wait_ms.and_then(|elapsed| {
                        tokio::time::Instant::now().checked_add(Duration::from_millis(
                            wait.saturating_mul(1000).saturating_sub(elapsed),
                        ))
                    });
                }
                Ok(Incoming::Frame(Frame::Started {
                    job_id,
                    seq,
                    queue_wait_ms,
                    started_at_ms,
                    path_mapping,
                })) if job_id == build_server_id => {
                    self.storage.started(id, hosted, started_at_ms)?;
                    self.submission_ready(id);
                    self.report_queue_started(id);
                    queue_deadline = None;
                    if seq < cursor {
                        continue;
                    }
                    cursor = seq.saturating_add(1);
                    let mut started = Started::new(seq, queue_wait_ms, started_at_ms);
                    started.path_mapping = path_mapping;
                    delivery_cursor = delivery_cursor.max(seq.saturating_add(1));
                    hosted_result::emit_follow_record(
                        owner.as_deref(),
                        tx,
                        StreamRecord::Started(started),
                    )
                    .await?;
                    backoff = 1;
                    reconnect_delay = 1;
                }
                Ok(Incoming::Frame(Frame::Output(output))) => {
                    self.submission_ready(id);
                    if output.seq < cursor {
                        continue;
                    }
                    cursor = output.seq.saturating_add(1);
                    // Unknown streams still advance the replay cursor; they are
                    // not terminal and cannot authorize a local fallback.
                    if matches!(output.stream, OutputStream::Stdout | OutputStream::Stderr) {
                        delivery_cursor = delivery_cursor.max(output.seq.saturating_add(1));
                        hosted_result::emit_follow_record(
                            owner.as_deref(),
                            tx,
                            StreamRecord::Output(output),
                        )
                        .await?;
                    }
                    backoff = 1;
                    reconnect_delay = 1;
                }
                Ok(Incoming::Frame(Frame::ReturnResult(mut result)))
                    if result.job_id == build_server_id =>
                {
                    if result.seq < cursor {
                        continue;
                    }
                    cursor = result.seq.saturating_add(1);
                    result.job_id = id;
                    let asked_for = match &mut result.returned_files {
                        Some(files) => asked.keep(id, files, |file| &mut file.path),
                        None => asked.has(id, 0),
                    };
                    if asked_for {
                        self.storage.return_result(result)?;
                    }
                    backoff = 1;
                    reconnect_delay = 1;
                }
                // Chunked returned files go to the job stream as they arrive;
                // only the agent route ever asks for them. A replay after the
                // runner's retention window sends the manifest without its
                // chunks, leaving a gap in seq that the caller accepts.
                Ok(Incoming::Frame(Frame::ReturnChunk(mut chunk)))
                    if chunk.job_id == build_server_id =>
                {
                    if chunk.seq < cursor {
                        continue;
                    }
                    cursor = chunk.seq.saturating_add(1);
                    chunk.job_id = id;
                    delivery_cursor = delivery_cursor.max(chunk.seq.saturating_add(1));
                    if !asked.has(id, chunk.path_index as usize) {
                        continue;
                    }
                    self.report_file_part(id);
                    hosted_result::emit_follow_record(
                        owner.as_deref(),
                        tx,
                        StreamRecord::ReturnChunk(chunk),
                    )
                    .await?;
                    backoff = 1;
                    reconnect_delay = 1;
                }
                Ok(Incoming::Frame(Frame::ReturnManifest(mut manifest)))
                    if manifest.job_id == build_server_id =>
                {
                    if manifest.seq < cursor {
                        continue;
                    }
                    cursor = manifest.seq.saturating_add(1);
                    manifest.job_id = id;
                    delivery_cursor = delivery_cursor.max(manifest.seq.saturating_add(1));
                    if !asked.keep(id, &mut manifest.files, |file| &mut file.path) {
                        continue;
                    }
                    hosted_result::emit_follow_record(
                        owner.as_deref(),
                        tx,
                        StreamRecord::ReturnManifest(manifest),
                    )
                    .await?;
                    backoff = 1;
                    reconnect_delay = 1;
                }
                Ok(Incoming::Unknown(seq)) => {
                    if let Some(seq) = seq {
                        cursor = cursor.max(seq.saturating_add(1));
                    }
                }
                Ok(Incoming::Frame(Frame::Terminal(mut terminal))) => {
                    if terminal.job_id != build_server_id {
                        self.log_hosted_failure(id, "terminal", "terminal job ID mismatch");
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "terminal job ID mismatch",
                        ));
                    }
                    terminal.job_id = id;
                    if !completed_replay && self.rebooks_cut_upload(id, &terminal) {
                        // Return the proof to the owner after releasing this transport.
                        return Err(io::Error::other(restart::InterruptedUpload(terminal)));
                    }
                    if completed_replay {
                        let state = self.hosted_state(id).unwrap();
                        let terminal = state.received_terminal(terminal, self.pending(id));
                        if state.replay_end_seq.is_some_and(|end| cursor < end)
                            || terminal.outcome == Outcome::HistoryExpired
                            || (state.has_real_terminal()
                                && state
                                    .terminal
                                    .as_ref()
                                    .is_some_and(|stored| stored.outcome != terminal.outcome))
                        {
                            return self.hosted_history_expired(id, tx).await.map(|_| false);
                        }
                        return emit(tx, StreamRecord::Terminal(terminal))
                            .await
                            .map(|_| false);
                    }
                    // A retry is safe only when the runner proves the command never started.
                    if !matches!(terminal.outcome, Outcome::RefusedBeforeStart { .. }) {
                        terminal.retry_after_ms = None;
                    }
                    terminal.refusal_detail = terminal.refusal_detail.map(bounded_detail);
                    if hosted {
                        terminal = self.persist_hosted_terminal_with_sequence(
                            id,
                            terminal,
                            (cursor != u64::MAX).then_some(cursor),
                        )?;
                        log_hosted_terminal(id, &terminal);
                    }
                    let boat = hosted
                        && self
                            .hosted_state(id)
                            .and_then(|s| s.placement)
                            .is_some_and(|p| p.is_overflow());
                    if boat {
                        if let Some(owner) = &owner {
                            let await_caller = !matches!(
                                terminal.outcome,
                                Outcome::Cancelled | Outcome::RefusedBeforeStart { .. }
                            );
                            if !owner
                                .wait_boat_subscribers(delivery_cursor, await_caller)
                                .await
                            {
                                drop(channel.take());
                                continue;
                            }
                        }
                    }
                    if boat
                        && self
                            .hosted_client(self.hosted_state(id).unwrap())
                            .finish(id, Some(&terminal), &self.storage)
                            .await?
                    {
                        return self.lost_sandbox(id, tx).await.map(|_| false);
                    }
                    self.storage.terminal_observed(id)?;
                    if hosted {
                        if self
                            .storage
                            .job(id)
                            .is_some_and(|job| job.hosted_cancel_complete())
                        {
                            self.storage.cancel(id, false)?;
                        }
                        self.storage.hosted_update(id, |state| {
                            if state
                                .terminal
                                .as_ref()
                                .is_none_or(|t| matches!(t.outcome, Outcome::OutcomeUnknown))
                                || state.awaiting_cancel_terminal()
                            {
                                state.terminal = Some(terminal.clone());
                            }
                        })?;
                        if self
                            .hosted_state(id)
                            .and_then(|s| s.placement)
                            .is_some_and(|p| p.is_overflow())
                        {
                            return self.finish_hosted(id, false, tx).await.map(|_| false);
                        }
                        hosted_terminal_deadline =
                            Some(tokio::time::Instant::now() + Duration::from_secs(5));
                        if let Some(owner) = &owner {
                            owner.begin_first_party_delivery();
                        }
                        continue;
                    }
                    // Retain only the terminal summary, not the output stream, so
                    // status no longer depends on runner retention.
                    self.storage.remote_terminal(terminal.clone())?;
                    self.storage.cancel(id, false)?;
                    return emit(tx, StreamRecord::Terminal(terminal))
                        .await
                        .map(|_| false);
                }
                Ok(Incoming::Frame(Frame::HostedTerminal(terminal)))
                    if hosted && terminal.job_id == build_server_id =>
                {
                    if completed_replay {
                        return self.hosted_history_expired(id, tx).await.map(|_| false);
                    }
                    let state = self.hosted_state(id).unwrap();
                    if state.terminal.is_none()
                        || state.placement.as_ref().is_none_or(|p| {
                            terminal.placement != crate::hosted::placement::terminal_placement(p)
                        })
                        || state.max_runtime_s != Some(terminal.max_runtime_s)
                    {
                        self.log_hosted_failure(
                            id,
                            "hosted_terminal",
                            "terminal does not match stored route",
                        );
                        return Err(io::Error::other(
                            "hosted terminal does not match stored route",
                        ));
                    }
                    self.storage
                        .hosted_update(id, |state| state.settled(terminal))?;
                    return self.finish_hosted(id, false, tx).await.map(|_| false);
                }
                Ok(Incoming::Frame(Frame::WithdrawReply { .. })) => {}
                Ok(Incoming::Frame(Frame::CancelReply(reply)))
                    if hosted && reply.job_id == build_server_id =>
                {
                    tracing::info!(job_id = %id, step = "cancel", cause = "runner acknowledged cancellation", "hosted cancellation acknowledged");
                    self.storage
                        .cancel_acknowledged_with_owner(id, owner.is_some())?;
                    if owner.is_none()
                        && self.hosted_state(id).is_some_and(|state| {
                            state.pending_finish.is_some()
                                && state.placement.as_ref().is_some_and(|p| p.is_overflow())
                        })
                    {
                        drop(channel.take());
                        return self.finish_hosted(id, false, tx).await.map(|_| false);
                    }
                    if self
                        .hosted_state(id)
                        .is_some_and(|s| s.awaiting_cancel_terminal())
                    {
                        // A queued cancellation can create a tombstone without a
                        // live job stream. Ask for its retained result on the same
                        // connection instead of treating the acknowledgment as an
                        // execution outcome or waiting only for billing.
                        let _ = channel
                            .as_ref()
                            .unwrap()
                            .send(Frame::Attach(AttachRequest::new(build_server_id, cursor)))
                            .await;
                        hosted_terminal_deadline
                            .get_or_insert(tokio::time::Instant::now() + Duration::from_secs(30));
                    }
                }
                Ok(Incoming::Frame(Frame::Refusal(refusal)))
                    if refusal.job_id == Some(build_server_id)
                        && refusal.reason == RefusalReason::RequestRejected
                        && self.pending(id) =>
                {
                    // A refused stop is not a terminal. Keep reading this
                    // connection while the runner retries its durable intent.
                    self.log_hosted_failure(
                        id,
                        "cancel",
                        refusal.detail.as_deref().unwrap_or("runner refused cancel"),
                    );
                    cancel_retry_at = tokio::time::Instant::now() + Duration::from_secs(2);
                }
                other => {
                    if completed_replay && other.is_ok() {
                        // The server answered with something else than the output.
                        return self.hosted_history_expired(id, tx).await.map(|_| false);
                    }
                    if hosted {
                        // Name the close, so an outcome-unknown job says which
                        // connection ended and how.
                        let cause = incoming_cause(&other);
                        tracing::warn!(
                            job_id = %id,
                            step = if reattaches == 0 { "run" } else { "reattach" },
                            reattach = reattaches,
                            cursor,
                            cause,
                            "hosted job stream closed"
                        );
                        if completed_replay {
                            let next = self.replay_interrupted(
                                id,
                                &mut replay,
                                cursor,
                                &cause,
                                owner.as_deref(),
                            );
                            if let Some(result) = self.end_replay(id, next, tx).await {
                                return result;
                            }
                        }
                    }
                    channel = None;
                    // EOF cannot renew the acknowledgment's real-terminal wait.
                    if !self
                        .hosted_state(id)
                        .is_some_and(|state| state.awaiting_cancel_terminal())
                    {
                        hosted_terminal_deadline = None;
                    }
                    // EOF and write failure wake immediately; only failed
                    // reconnects back off, not the first status query.
                }
            }
        }
    }
    async fn pause(&self, seconds: u64, wake: &mut watch::Receiver<bool>, open: &mut bool) {
        tokio::select! { _ = tokio::time::sleep(Duration::from_secs(seconds)) => {}, result = wake.changed(), if *open => { if result.is_err() { *open = false; } } }
    }
    /// Idempotent acknowledgement means intent is durable locally. If detached,
    /// a retry task sends it without depending on an attach caller staying alive.
    pub async fn cancel(&self, request: CancelRequest) -> io::Result<CancelReply> {
        let id = request.job_id;
        let job = self.storage.job(id);
        Self::check_followup_route(job.as_ref())?;
        // An unbound local refusal reached no runner. Bound direct records and
        // unconfirmed cancellation still need their persisted follow-up route.
        if job.is_some_and(|job| {
            job.runner_instance.is_none()
                && !job.pending_cancel
                && job
                    .local_terminal
                    .is_some_and(|terminal| terminal.ran == Some(Ran::None))
                && self.hosted_state(id).is_none_or(|state| !state.run_sent())
        }) {
            return Ok(CancelReply::new(id));
        }
        let started = tokio::time::Instant::now();
        let elapsed_ms = || started.elapsed().as_millis() as u64;
        tracing::info!(job_id = %id, "job cancel received from caller");
        let build_server = self.hosted_state(id).is_none();
        if build_server {
            self.connector_for_job(id)?;
        }
        if self.hosted_state(id).is_some_and(|s| s.terminal.is_some()) {
            if self.pending(id) {
                self.retry_cancel(id);
            }
            return Ok(CancelReply::new(id));
        }
        // Mark the delivery before the intent is persisted, so the job's
        // stream never acts on a pending cancel this call is about to send.
        let _delivering = build_server.then(|| self.deliver_cancel(id));
        self.storage.cancel(id, true)?;
        tracing::info!(job_id = %id, elapsed_ms = elapsed_ms(), "job cancel intent persisted");
        if self.hosted_state(id).is_some() {
            tracing::info!(job_id = %id, step = "cancel", cause = "caller requested cancellation", "hosted cancellation requested");
        }
        // The task streaming a hosted job already owns its only allowed attach
        // connection. Its wake interrupts both following and upload, rather
        // than opening a conflicting second connection from this caller.
        let owner = self.hosted_results.lock().unwrap().get(&id).cloned();
        if let Some(owner) = owner {
            owner.wake.send_replace(true);
            let delivering = self.hosted_cancels.lock().unwrap().contains_key(&id);
            if delivering {
                let _ = self.send_cancel(id).await;
            }
            return Ok(CancelReply::new(id));
        }
        if self.hosted_state(id).is_some() && self.storage.has_live_stream(id) {
            return Ok(CancelReply::new(id));
        }
        // Own detached Boat cleanup before awaiting delivery. Internal delivery
        // callers may still be reading a real terminal and own their settlement.
        if self
            .hosted_state(id)
            .is_some_and(|s| s.placement.is_some_and(|p| p.is_overflow()))
        {
            self.recover_hosted(id);
        }
        if self
            .send_cancel(id)
            .await
            .inspect_err(|error| self.log_hosted_failure(id, "cancel", error))
            .is_err()
        {
            tracing::info!(job_id = %id, elapsed_ms = elapsed_ms(), "job cancel not delivered; retrying in the background");
            self.retry_cancel(id);
        } else {
            tracing::info!(job_id = %id, elapsed_ms = elapsed_ms(), "job cancel delivered to runner");
        }
        Ok(CancelReply::new(id))
    }
    fn retry_cancel(&self, id: Uuid) {
        if let Some(owner) = self.hosted_results.lock().unwrap().get(&id) {
            owner.wake.send_replace(true);
            return;
        }
        if self
            .hosted_state(id)
            .is_some_and(|s| !s.run_sent() || s.placement.as_ref().is_some_and(|p| p.is_overflow()))
        {
            self.recover_hosted(id);
            return;
        }
        let motor = self.clone();
        tokio::spawn(async move {
            let mut delay = 1;
            while motor.pending(id) {
                if motor.send_cancel(id).await.is_ok() {
                    if let Some(state) = motor.hosted_state(id).filter(|s| s.terminal.is_some()) {
                        let terminal = state.terminal.clone();
                        let _ = motor
                            .hosted_client(state)
                            .finish(id, terminal.as_ref(), &motor.storage)
                            .await;
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_secs(delay)).await;
                delay = (delay * 2).min(30);
            }
        });
    }
    pub async fn status(&self) -> StatusReply {
        self.disk_status().await.status
    }
    pub async fn disk_status(&self) -> RunnerStatusReply {
        self.runner_status()
            .await
            .unwrap_or_else(|_| RunnerStatusReply {
                status: StatusReply::new(0, Vec::new(), false, Vec::new(), String::new()),
                disk: None,
                health: None,
            })
    }
    async fn runner_status(&self) -> io::Result<RunnerStatusReply> {
        self.runner_status_for(None).await
    }
    pub(crate) async fn runner_status_for(
        &self,
        platform: Option<&Platform>,
    ) -> io::Result<RunnerStatusReply> {
        let hosted = matches!(
            platform,
            None | Some(Platform::Linux | Platform::Macos | Platform::Windows)
        );
        #[cfg(any(test, feature = "operator-direct-probe"))]
        let hosted = hosted
            && !(self.test_fixture_direct_route
                && matches!(platform, None | Some(Platform::Linux)));
        if hosted {
            // This is the aggregate exec.status view, not a direct-runner probe.
            // Component health uses its own status request so an intentionally
            // skipped aggregate probe is never counted as a connection failure.
            return Ok(RunnerStatusReply {
                status: StatusReply::new(0, Vec::new(), false, Vec::new(), "hosted"),
                disk: None,
                health: None,
            });
        }
        self.direct_runner_status_for(platform, "runner_status")
            .await
    }
    async fn direct_runner_status_for(
        &self,
        platform: Option<&Platform>,
        initiator: &'static str,
    ) -> io::Result<RunnerStatusReply> {
        #[cfg(any(test, feature = "operator-direct-probe"))]
        if self.test_fixture_direct_route && matches!(platform, None | Some(Platform::Linux)) {
            let connector = self.connector_for_target(self.config.stored_target(None)?)?;
            return Self::status_from_connector(&connector, initiator).await;
        }
        let _ = initiator;
        Err(self.config.direct_platform_error(platform))
    }
    #[cfg(any(test, feature = "operator-direct-probe"))]
    async fn status_from_connector(
        connector: &InstanceConnector,
        initiator: &'static str,
    ) -> io::Result<RunnerStatusReply> {
        let mut channel = Channel::open_with_cause(
            connector,
            Uuid::now_v7(),
            connector.handshake_context(initiator),
        )
        .await
        .map_err(|(reason, cause)| {
            io::Error::other(format!("connect to runner: {reason:?}: {cause}"))
        })?;
        channel
            .send(Frame::Status)
            .await
            .map_err(|error| io::Error::other(format!("send runner status: {error}")))?;
        match channel
            .next()
            .await
            .map_err(|error| io::Error::other(format!("receive runner status: {error}")))?
        {
            Incoming::Frame(Frame::StatusReply(reply)) => Ok(reply),
            _ => Err(io::Error::other("expected runner status_reply")),
        }
    }
    pub async fn job_status(&self, id: Uuid) -> io::Result<JobStatusReply> {
        tokio::time::timeout(Duration::from_secs(5), self.job_status_inner(id))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "job status timed out"))?
    }

    async fn job_status_inner(&self, id: Uuid) -> io::Result<JobStatusReply> {
        self.storage.retain_job(id, None)?;
        let job = self.storage.job(id);
        Self::check_followup_route(job.as_ref())?;
        let lease_wait = self.hosted_lease_wait_status(id, job.as_ref());
        // A broker-reported wait for the checkout or for another build of the
        // project is more specific than the restart notice.
        let notice = job.as_ref().and_then(|job| self.wait_notice(id, job));
        if notice.is_some()
            && !lease_wait
                .as_ref()
                .is_some_and(|(_, cause)| cause.outweighs_notice())
            && job.as_ref().is_some_and(|job| {
                job.local_terminal.is_none()
                    && job.hosted_route().is_some_and(|route| {
                        route.terminal.is_none() && (!route.run_sent() || job.interrupted_upload())
                    })
            })
        {
            return Ok(JobStatusReply {
                state: "queued".into(),
                waiting_on: notice.map(Into::into),
                ..hosted_result::empty_status(id)
            });
        }
        if let Some((reply, _)) = lease_wait {
            return Ok(reply);
        }
        if self.hosted_state(id).is_some_and(|state| {
            state.run_sent() || self.hosted_results.lock().unwrap().contains_key(&id)
        }) {
            if let Some(terminal) = self
                .storage
                .job(id)
                .filter(|job| job.hosted_complete())
                .and_then(|job| job.hosted_route()?.terminal)
            {
                return Ok(JobStatusReply {
                    blocker: None,
                    job_id: id,
                    state: "terminal".into(),
                    waiting_on: None,
                    queue_wait_ms: Some(terminal.queue_wait_ms),
                    terminal: Some(terminal),
                    unit: None,
                    unit_alive: None,
                });
            }
            return Ok(self
                .hosted_result_status(id, crate::hosted::now_s().saturating_mul(1000))
                .await);
        }
        // Use the stored pre-Run refusal when no runner received the job.
        let hosted_never_sent = self.hosted_state(id).is_some_and(|route| !route.run_sent());
        if let Some(terminal) = job
            .as_ref()
            .filter(|job| {
                job.direct_secret_hash.is_some()
                    || job.health_retired()
                    || hosted_never_sent
                    || (job.runner_instance.is_none()
                        && job.hosted.is_none()
                        && job.local_terminal.is_some())
            })
            .and_then(|job| job.remote_terminal.as_ref().or(job.local_terminal.as_ref()))
        {
            return Ok(JobStatusReply {
                blocker: None,
                job_id: id,
                state: "terminal".into(),
                waiting_on: None,
                queue_wait_ms: Some(terminal.queue_wait_ms),
                terminal: Some(terminal.clone()),
                unit: None,
                unit_alive: None,
            });
        }
        if let Some(state) = self.hosted_state(id).filter(|s| s.terminal.is_some()) {
            if state.billing == crate::BillingStatus::Pending {
                let (tx, mut rx) = mpsc::channel(32);
                let (_, wake) = watch::channel(false);
                self.follow(id, u64::MAX, None, &tx, wake).await?;
                let _ = rx.try_recv();
            }
            return Ok(JobStatusReply {
                blocker: None,
                job_id: id,
                state: "terminal".into(),
                waiting_on: None,
                terminal: self.hosted_state(id).and_then(|s| s.terminal),
                unit: None,
                unit_alive: None,
                queue_wait_ms: self
                    .hosted_state(id)
                    .and_then(|s| s.terminal.map(|t| t.queue_wait_ms)),
            });
        }
        let mut channel = match self.open_job_channel(id, "job_status").await {
            Ok(channel) => channel,
            Err(crate::hosted::Error::Finished | crate::hosted::Error::Released)
                if self.hosted_state(id).is_some() =>
            {
                let (tx, _rx) = mpsc::channel(1);
                self.finish_hosted(id, true, &tx).await?;
                return Ok(JobStatusReply {
                    blocker: None,
                    job_id: id,
                    state: "terminal".into(),
                    waiting_on: None,
                    terminal: self.hosted_state(id).and_then(|s| s.terminal),
                    unit: None,
                    unit_alive: None,
                    queue_wait_ms: None,
                });
            }
            Err(error) => return Err(io::Error::other(format!("job_id={id}: {error:?}"))),
        };
        let build_server_id = self.build_server_id(id);
        channel
            .send(Frame::JobStatus {
                job_id: build_server_id,
            })
            .await?;
        match channel.next().await? {
            Incoming::Frame(Frame::JobStatusReply(mut reply))
                if reply.job_id == build_server_id =>
            {
                reply.job_id = id;
                if let Some(terminal) = reply.terminal.as_mut() {
                    terminal.job_id = id;
                }
                if let Some(terminal) = reply
                    .terminal
                    .as_ref()
                    .filter(|_| self.hosted_state(id).is_some())
                {
                    self.persist_hosted_terminal(id, terminal.clone())?;
                    drop(channel);
                    let (tx, _rx) = mpsc::channel(1);
                    let (_, wake) = watch::channel(false);
                    self.follow(id, u64::MAX, None, &tx, wake).await?;
                    reply.terminal = self.hosted_state(id).and_then(|s| s.terminal);
                }
                Ok(reply)
            }
            _ => Err(io::Error::other(format!(
                "job_id={id}: expected job_status_reply"
            ))),
        }
    }
    /// Whether this client still has the job's record.
    pub(crate) fn records(&self, id: Uuid) -> bool {
        self.storage.job(id).is_some()
    }
    pub(crate) fn direct_checkout(&self, id: Uuid) -> Option<String> {
        self.storage.job(id)?.workspace_key
    }
    fn connector_for_target(
        &self,
        target: crate::config::RunnerTarget,
    ) -> io::Result<InstanceConnector> {
        let connector = self
            .connector
            .clone()
            .ok_or_else(|| io::Error::other("the job used the retired direct Linux route"))?;
        Ok(InstanceConnector { connector, target })
    }
    fn connector_for_job(&self, id: Uuid) -> io::Result<InstanceConnector> {
        let job = self.storage.job(id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "job not recorded by this client")
        })?;
        Self::check_followup_route(Some(&job))?;
        // Keep validating stored bindings, including records that predate the
        // instance field. Only a caller that injects a connector can use them.
        let target = self.config.stored_target(job.runner_instance.as_deref())?;
        self.connector_for_target(target)
    }
}

pub(crate) fn bounded_detail(mut detail: String) -> String {
    let mut end = detail.len().min(REFUSAL_DETAIL_MAX_BYTES);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    detail.truncate(end);
    detail
}

#[cfg(test)]
mod snapshot_detail_tests;

fn runner_refusal_fields(refusal: &Refusal) -> (RefusalReason, Option<String>) {
    if let Some(full) = &refusal.disk_full {
        (RefusalReason::RunnerDiskFull, Some(full.diagnostic()))
    } else if refusal.reason == RefusalReason::RunnerDraining {
        (
            RefusalReason::RunnerDraining,
            Some("runner_draining".into()),
        )
    } else {
        (
            refusal.reason.clone(),
            refusal.detail.clone().map(bounded_detail),
        )
    }
}
async fn emit(tx: &mpsc::Sender<io::Result<StreamRecord>>, record: StreamRecord) -> io::Result<()> {
    // Caller disconnection is ordinary detach. The runner retains history; the
    // module must not keep a full output stream in memory or cancel the job.
    tx.send(Ok(record))
        .await
        .map_err(|_| io::Error::other("caller detached"))
}

#[cfg(test)]
#[path = "queue_tests.rs"]
mod queue_tests;

#[cfg(test)]
mod boat_capacity_tests;
#[cfg(test)]
mod boat_only_tests;
#[cfg(test)]
mod cut_upload_tests;
#[cfg(test)]
mod fleet_capacity_tests;
#[cfg(test)]
mod fleet_routing_tests;
#[cfg(test)]
mod hosted_refusal_tests;
#[cfg(test)]
pub(crate) mod pinned_routing_tests;
#[cfg(test)]
mod vm_broker_routing_tests;
#[cfg(test)]
mod wsl_tests;

#[cfg(test)]
mod outcome_unknown_tests;

#[cfg(test)]
#[path = "started_tests.rs"]
mod started_tests;

#[cfg(test)]
#[path = "resubmit_tests.rs"]
mod resubmit_tests;

#[cfg(test)]
#[path = "post_connect_tests.rs"]
mod post_connect_tests;

#[cfg(test)]
#[path = "cancel_delivery_tests.rs"]
mod cancel_delivery_tests;

#[cfg(test)]
#[path = "cancel_provisioning_tests.rs"]
mod cancel_provisioning_tests;
#[cfg(test)]
#[path = "late_grant_tests.rs"]
mod late_grant_tests;

fn incoming_cause(incoming: &io::Result<Incoming>) -> String {
    match incoming {
        Err(error) => error.to_string(),
        Ok(Incoming::Frame(frame)) => format!(
            "unexpected {} frame",
            serde_json::to_value(frame)
                .ok()
                .and_then(|value| value["type"].as_str().map(str::to_owned))
                .unwrap_or_default()
        ),
        Ok(Incoming::Unknown(_)) => "unknown frame".into(),
    }
}

fn log_refusal(id: Uuid, refusal: &Refusal) {
    let detail = refusal
        .detail
        .as_deref()
        .map(crate::diagnostics::detail_tail);
    tracing::warn!(job_id = %id, reason = ?refusal.reason, refusal_detail = ?detail,
        retry_after_ms = refusal.retry_after_ms, "runner admission refused");
}

/// Log the terminal a hosted runner sent, before ck-motor settles the lease
/// with it. A runner can end a running job as outcome_unknown on a live
/// connection; without this line the log would show only the settlement.
fn log_hosted_terminal(id: Uuid, terminal: &TerminalRecord) {
    let cause = terminal
        .refusal_detail
        .as_deref()
        .unwrap_or("no detail from the runner");
    if matches!(terminal.outcome, Outcome::OutcomeUnknown) {
        tracing::warn!(job_id = %id, step = "terminal", cause, wall_ms = terminal.wall_ms,
            killed = ?terminal.killed, "hosted runner reported outcome unknown");
    } else {
        tracing::info!(job_id = %id, step = "terminal", outcome = ?terminal.outcome, cause,
            wall_ms = terminal.wall_ms, killed = ?terminal.killed, "hosted runner terminal");
    }
}

#[cfg(test)]
mod delivery_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    struct TerminalPeer;
    impl Connector for TerminalPeer {
        fn connect(
            &self,
            id: Uuid,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = io::Result<Box<dyn crate::transport::Duplex>>>
                    + Send
                    + '_,
            >,
        > {
            Box::pin(async move {
                let (client, mut peer) = tokio::io::duplex(65536);
                tokio::spawn(async move {
                    assert!(matches!(
                        read_frame_async(&mut peer).await.unwrap(),
                        Some(Frame::Hello { .. })
                    ));
                    write_frame_async(
                        &mut peer,
                        &Frame::Hello {
                            return_paths: false,
                            return_chunked_max_bytes: None,
                            job_vm_memory_mib: None,
                            return_chunked: false,
                            queue_move: false,
                            sibling_paths: false,
                            dependency_deltas: false,
                            payload_records: false,
                            protocol_version: PROTOCOL_VERSION,
                            started: false,
                            default_branch_tip: false,
                            gate_jobs: false,
                            platforms: Vec::new(),
                        },
                    )
                    .await
                    .unwrap();
                    loop {
                        match read_frame_async(&mut peer).await.unwrap() {
                            Some(Frame::Heartbeat { .. }) => continue,
                            Some(Frame::Attach(request)) => {
                                assert_eq!(request.job_id, id);
                                break;
                            }
                            other => panic!("expected attach, got {other:?}"),
                        }
                    }
                    write_frame_async(
                        &mut peer,
                        &Frame::Terminal({
                            let mut terminal =
                                TerminalRecord::new(id, Outcome::Exit { code: 0 }, 1, 0, 0)
                                    .with_ran(Ran::Remote);
                            terminal.queue_wait_ms = 27;
                            terminal
                        }),
                    )
                    .await
                    .unwrap();
                });
                Ok(Box::new(client) as Box<dyn crate::transport::Duplex>)
            })
        }
    }

    #[tokio::test]
    async fn remote_terminal_is_observed_before_delivery_is_acknowledged() {
        let scratch = ScratchDir::new("motor-remote-terminal-delivery");
        let motor =
            Motor::with_connector(Config::default(), &scratch, Arc::new(TerminalPeer)).unwrap();
        let id = Uuid::now_v7();
        motor.storage.create(id, 60, None, None, false).unwrap();
        let mut stream = motor.attach(AttachRequest::new(id, 0)).unwrap();
        let record = tokio::time::timeout(Duration::from_secs(5), stream.records.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(record, StreamRecord::Terminal(_)));
        let job = motor.storage.job(id).unwrap();
        assert!(job.terminal_observed_at_ms.is_some());
        assert!(job.terminal_delivered_at_ms.is_none());
        assert!(
            job.local_terminal.is_none(),
            "remote replay must still include the runner's output"
        );
        stream.acknowledge_terminal().unwrap();
        assert!(motor
            .storage
            .job(id)
            .unwrap()
            .terminal_delivered_at_ms
            .is_some());
    }

    #[tokio::test]
    async fn finished_direct_status_survives_restart_without_a_runner_connection() {
        let scratch = ScratchDir::new("motor-finished-status");
        let motor = Motor::with_connector(
            Config {
                runner_instance: "linux-runner".into(),
                ..Config::default()
            },
            &scratch,
            Arc::new(TerminalPeer),
        )
        .unwrap();
        let id = Uuid::now_v7();
        let secret = crate::direct_secret::DirectSecret::mint().unwrap();
        motor
            .storage
            .create(id, 60, None, Some("linux-runner".into()), false)
            .unwrap();
        motor
            .storage
            .set_direct_secret_hash(id, secret.hash())
            .unwrap();
        let checkout = scratch.path().join("submitting-checkout");
        motor
            .storage
            .retain_job(id, Some(checkout.to_str().unwrap().into()))
            .unwrap();
        let mut stream = motor.attach(AttachRequest::new(id, 0)).unwrap();
        let record = stream.records.recv().await.unwrap().unwrap();
        assert!(matches!(record, StreamRecord::Terminal(_)));
        stream.acknowledge_terminal().unwrap();
        drop(stream);
        motor.close().await;
        let peer = Arc::new(crate::hosted::tests::harness::NoSsh(
            std::sync::atomic::AtomicUsize::new(0),
        ));
        let motor = Motor::with_connector(Config::default(), &scratch, peer.clone()).unwrap();
        assert!(motor.direct_authorized(id, Some(secret.expose())));
        let status = motor.job_status(id).await.unwrap();
        assert_eq!(status.state, "terminal");
        let terminal = status.terminal.unwrap();
        assert_eq!(terminal.outcome, Outcome::Exit { code: 0 });
        assert_eq!(terminal.ran, Some(Ran::Remote));
        assert_eq!(status.queue_wait_ms, Some(27));
        assert_eq!(motor.direct_placement(id).as_deref(), Some("linux-runner"));
        let subc_client_rs::HandlerOutcome::Response(bytes) =
            crate::module::status_reply(&motor, &serde_json::json!({"job_id": id}))
                .await
                .unwrap()
        else {
            panic!("expected status response");
        };
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["placement"], "linux-runner");
        assert_eq!(value["placement_wait_ms"], 0);
        assert_eq!(value["runner_queue_wait_ms"], 27);
        assert!(value.get("checkout").is_none(), "agent status is unchanged");
        assert!(value
            .get(crate::module::CANCEL_CHECKOUT_FORCE_FIELD)
            .is_none());
        for (requires_force, expected) in [(true, None), (false, Some(false))] {
            let subc_client_rs::HandlerOutcome::Response(bytes) =
                crate::module::direct_status_reply(&motor, id, requires_force)
                    .await
                    .unwrap()
            else {
                panic!("expected direct status response");
            };
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["checkout"], checkout.to_str().unwrap());
            assert_eq!(
                value.get(crate::module::CANCEL_CHECKOUT_FORCE_FIELD),
                expected.map(serde_json::Value::Bool).as_ref()
            );
        }
        assert_eq!(peer.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn direct_status_omits_checkout_when_not_stored() {
        let scratch = ScratchDir::new("motor-unknown-checkout-status");
        let motor = Motor::open(Config::default(), &scratch).unwrap();
        let id = Uuid::now_v7();
        motor.storage.create(id, 60, None, None, false).unwrap();
        motor
            .storage
            .local_terminal(TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0))
            .unwrap();
        let subc_client_rs::HandlerOutcome::Response(bytes) =
            crate::module::direct_status_reply(&motor, id, true)
                .await
                .unwrap()
        else {
            panic!("expected direct status response");
        };
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value.get("checkout").is_none());
    }

    #[tokio::test]
    async fn closed_route_send_is_a_quiet_detach_without_terminal_acknowledgement() {
        let scratch = ScratchDir::new("motor-closed-route-send");
        let motor = Motor::open(Config::default(), &scratch).unwrap();
        let stream = motor
            .refuse_before_start(RefusalReason::RunnerFull, Some("test_capacity".into()))
            .unwrap();
        let id = stream.job_id;
        let mut sends = 0;
        crate::module::forward(std::future::pending(), stream, |_| {
            sends += 1;
            async { Err(io::Error::new(io::ErrorKind::NotConnected, "route closed")) }
        })
        .await
        .expect("a withdrawn reply destination is not a job failure");
        assert_eq!(sends, 1);
        assert!(motor
            .storage
            .job(id)
            .unwrap()
            .terminal_delivered_at_ms
            .is_none());
        crate::module::forward(
            std::future::pending(),
            motor.attach(AttachRequest::new(id, 0)).unwrap(),
            |record| async move {
                assert!(matches!(record, StreamRecord::Terminal(_)));
                Ok(())
            },
        )
        .await
        .unwrap();
        assert!(motor
            .storage
            .job(id)
            .unwrap()
            .terminal_delivered_at_ms
            .is_some());
    }

    #[tokio::test]
    async fn terminal_delivery_is_durable_only_after_successful_forwarding() {
        let scratch = ScratchDir::new("motor-terminal-delivery");
        let motor = Motor::open(Config::default(), &scratch).unwrap();
        let stream = motor
            .refuse_before_start(RefusalReason::RunnerFull, Some("test_capacity".into()))
            .unwrap();
        let id = stream.job_id;
        let result = crate::module::forward(std::future::pending(), stream, |_| async {
            Err(io::Error::other("caller disconnected"))
        })
        .await;
        assert!(result.is_err());
        let job = motor.storage.job(id).unwrap();
        assert!(job.terminal_observed_at_ms.is_some());
        assert!(job.terminal_delivered_at_ms.is_none());

        let stream = motor.attach(AttachRequest::new(id, 0)).unwrap();
        crate::module::forward(std::future::pending(), stream, |record| async move {
            assert!(matches!(record, StreamRecord::Terminal(_)));
            Ok(())
        })
        .await
        .unwrap();
        let job = motor.storage.job(id).unwrap();
        assert!(job.terminal_delivered_at_ms.is_some());
        assert!(job.retain_until_ms.unwrap() > job.terminal_delivered_at_ms.unwrap());
        drop(motor);
        let reopened = Motor::open(Config::default(), &scratch).unwrap();
        assert!(reopened
            .storage
            .job(id)
            .unwrap()
            .terminal_delivered_at_ms
            .is_some());
    }
}
