use crate::helper::{read_json, write_json, Control, FRAME_LIMIT};
use crate::local_runner::{ControlStream, RelayStream};
use crate::state::{ConnectionState, Error, Host, LeaseState, QuotaUpdate, Refusal};
use anyhow::{bail, ensure, Context, Result};
use motor_lease::{
    bind_requester, check_token, AuthError, Challenge, Claims, KeySet, Nonces, Prelude, Purpose,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

mod host_mutex;
pub use host_mutex::{HostGuard, HostMutex};

#[derive(Default)]
pub struct LifecycleStream {
    boundary: Option<u64>,
}
impl LifecycleStream {
    pub fn boundary(&mut self, frame: &Value) -> Result<bool> {
        if frame["type"] != "event_replay" {
            return Ok(false);
        }
        ensure!(self.boundary.is_none(), "duplicate replay boundary");
        let boundary: motor_protocol::TenantReplayBoundary = serde_json::from_value(frame.clone())?;
        self.boundary = Some(boundary.through_seq);
        Ok(true)
    }
    pub fn is_live(&self, seq: u64) -> bool {
        self.boundary.is_some_and(|through| seq > through)
    }
}

fn read_local_lifecycle_start(stream: &mut RelayStream) -> Result<Value> {
    // A successful connect may only have queued the socket behind the runner's
    // current subscriber. Bound the first frame, not the normally idle stream.
    struct InitialRead<'a> {
        stream: &'a mut RelayStream,
        deadline: std::time::Instant,
    }
    impl std::io::Read for InitialRead<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            use std::io::ErrorKind;
            let remaining = self
                .deadline
                .saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            self.stream.set_read_timeout(Some(remaining))?;
            self.stream.read(buf).map_err(|error| {
                // Blocking Unix socket read timeouts can return EAGAIN.
                if error.kind() == ErrorKind::WouldBlock {
                    ErrorKind::TimedOut.into()
                } else {
                    error
                }
            })
        }
    }
    let first = read_json(&mut InitialRead {
        stream,
        deadline: std::time::Instant::now() + Duration::from_secs(5),
    })?;
    stream.set_read_timeout(None)?;
    Ok(first)
}

/// Leases that can still put a job in the guest. Ended and Released leases
/// stay in the store for about an hour as usage evidence, so counting every
/// stored lease made a drained host look busy long after its last job.
fn active_leases(host: &Host) -> usize {
    host.snapshot
        .leases
        .values()
        .filter(|l| !matches!(l.state, LeaseState::Ended | LeaseState::Released))
        .count()
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Which party a client connection failed on.
#[derive(Debug, Clone, Copy)]
pub enum Side {
    /// The requester (ck-motor) at the far end of the TLS or forwarded stream.
    Client,
    /// The tenant runner behind the vsock or local job relay.
    Guest,
    /// motor-host itself: its journal, helper calls or internal tasks.
    Host,
}
impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Client => "client",
            Side::Guest => "guest",
            Side::Host => "host",
        }
    }
}

/// Attached as context to the error that ends a connection, so the listener
/// can log which side failed and at which protocol step. Holds no peer data.
#[derive(Debug, Clone, Copy)]
struct Closed {
    side: Side,
    step: &'static str,
}
impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed at {}", self.side.as_str(), self.step)
    }
}

/// The job a failed connection was for, once its token verified.
#[derive(Debug, Clone)]
struct ConnectionJob(String);
impl std::fmt::Display for ConnectionJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "job {}", self.0)
    }
}

trait At<T> {
    /// Tags a failure with the side and step it happened at.
    fn at(self, side: Side, step: &'static str) -> Result<T>;
}
impl<T, E: Into<anyhow::Error>> At<T> for std::result::Result<T, E> {
    fn at(self, side: Side, step: &'static str) -> Result<T> {
        self.map_err(|error| error.into().context(Closed { side, step }))
    }
}
fn closed(side: Side, step: &'static str, message: &'static str) -> anyhow::Error {
    anyhow::Error::msg(message).context(Closed { side, step })
}

/// What the connection log says about a connection [`serve`] ended with an
/// error: which side failed, at which step, the job if known and an error
/// class. Peer-supplied text (frame contents, JSON parse detail, tokens) never
/// reaches `cause`; only I/O errors, timeouts and this crate's own messages do.
pub struct CloseReport {
    pub side: &'static str,
    pub step: &'static str,
    pub jti: Option<String>,
    pub cause: String,
}
pub fn describe_close(error: &anyhow::Error) -> CloseReport {
    let closed = error.downcast_ref::<Closed>();
    let cause = error
        .chain()
        .find_map(|layer| {
            if let Some(io) = layer.downcast_ref::<std::io::Error>() {
                return Some(if io.kind() == std::io::ErrorKind::UnexpectedEof {
                    "eof".to_owned()
                } else {
                    format!("{:?}: {io}", io.kind())
                });
            }
            if layer.is::<tokio::time::error::Elapsed>() {
                return Some("timed out".to_owned());
            }
            if let Some(json) = layer.downcast_ref::<serde_json::Error>() {
                return Some(format!("invalid frame ({:?})", json.classify()));
            }
            if let Some(Error::Refused(reason)) = layer.downcast_ref::<Error>() {
                return Some(format!("refused {}", reason.wire()));
            }
            if let Some(Error::Journal(io)) = layer.downcast_ref::<Error>() {
                return Some(format!("journal {:?}: {io}", io.kind()));
            }
            None
        })
        .or_else(|| {
            error
                .downcast_ref::<&'static str>()
                .map(|s| (*s).to_owned())
        })
        .unwrap_or_else(|| "host error".to_owned());
    CloseReport {
        side: closed.map_or("unknown", |c| c.side.as_str()),
        step: closed.map_or("unknown", |c| c.step),
        jti: error.downcast_ref::<ConnectionJob>().map(|j| j.0.clone()),
        cause,
    }
}

/// Why [`Runtime::authenticate`] refused a lease hello. It holds no token or
/// key material, so the endpoint logs it whole; the requester only receives
/// the wire reason of `error`.
#[derive(Debug)]
pub struct AuthRefusal {
    pub error: Error,
    /// The first check that failed, such as `identity`, `kid` or `mem_mib`.
    pub check: &'static str,
    /// The job id, once the broker's signature over the token has verified.
    pub jti: Option<String>,
}

/// Records every lease refusal the endpoint sends, with the step and failing
/// check that produced it. Never pass token, key or signature material here.
fn log_refusal(stage: &'static str, reason: Refusal, check: &str, jti: Option<&str>) {
    tracing::info!(
        stage,
        reason = reason.wire(),
        check,
        jti = jti.unwrap_or(""),
        "lease_refused"
    );
}

pub struct Runtime {
    write_block_operation: Mutex<()>,
    #[cfg(unix)]
    job_resolvers: Arc<RwLock<Vec<String>>>,
    #[cfg(unix)]
    image_generations: Option<Arc<crate::jobs::images::Images>>,
    #[cfg(unix)]
    job_resources: Arc<dyn crate::jobs::Resources>,
    #[cfg(unix)]
    job_stops: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    /// Job VMs this host process already stopped through the helper, so exit
    /// collection releases only VMs that ended by themselves. Lost on restart,
    /// which costs one more (idempotent) helper stop.
    #[cfg(unix)]
    helper_stopped_jobs: Mutex<std::collections::BTreeSet<String>>,
    #[cfg(unix)]
    finished_jobs: Mutex<job::FinishedJobs>,
    #[cfg(unix)]
    job_exits: Mutex<Option<u64>>,
    #[cfg(unix)]
    job_adoptions: Mutex<BTreeMap<String, job::Adoption>>,
    #[cfg(unix)]
    overdue_setups: overdue_setup::OverdueSetups,
    #[cfg(unix)]
    job_launches: Mutex<BTreeMap<String, Arc<job::Launch>>>,
    #[cfg(unix)]
    job_recoveries: Mutex<BTreeMap<String, job::recovery::Worker>>,
    #[cfg(unix)]
    job_balloon: Mutex<job::balloon::Controller>,
    #[cfg(unix)]
    job_streams: Mutex<BTreeMap<String, Arc<job::stream::Stream>>>,
    pub broker_endpoint: String,
    pub jwks_url: String,
    pub host_id: String,
    pub host: Arc<HostMutex>,
    pub keys: RwLock<KeySet>,
    pub control: Arc<dyn Control>,
    pub fetch_keys: AtomicBool,
    last_key_refresh: Mutex<u64>,
    event_workers: Mutex<BTreeSet<String>>,
    terminal_workers: Mutex<BTreeSet<String>>,
    withdrawal_workers: Mutex<BTreeSet<String>>,
    lost_diagnostic_jobs: Mutex<BTreeMap<String, BTreeSet<String>>>,
    tenant_operations: BTreeMap<String, Arc<Mutex<()>>>,
    /// Closed tenants whose removal is running on its own thread.
    removal_workers: Mutex<BTreeSet<String>>,
    /// Start-refused tenants whose start retry is running on its own thread.
    start_retry_workers: Mutex<BTreeSet<String>>,
    #[cfg(unix)]
    pub(crate) sandbox_identity: Option<crate::sandbox::IdentityFile>,
}
impl Runtime {
    #[cfg(unix)]
    pub fn configure_job_resolvers(&self, resolvers: Vec<String>) -> Result<()> {
        ensure!(
            !resolvers.is_empty()
                && resolvers
                    .iter()
                    .all(|s| s.parse::<std::net::Ipv4Addr>().is_ok()),
            "job VM resolvers must be nonempty IPv4 addresses"
        );
        *self.job_resolvers.write().expect("job resolvers") = resolvers;
        Ok(())
    }
    /// Construct a runtime with durable image-generation support.
    #[cfg(unix)]
    pub fn with_image_generations(
        host_id: String,
        host: Host,
        control: Arc<dyn Control>,
    ) -> Arc<Self> {
        Self::with_broker_and_image_generations(
            host_id,
            host,
            control,
            motor_lease::ISSUER.into(),
            motor_lease::JWKS_URL.into(),
        )
    }

    #[cfg(unix)]
    pub fn with_broker_and_image_generations(
        host_id: String,
        host: Host,
        control: Arc<dyn Control>,
        broker_endpoint: String,
        jwks_url: String,
    ) -> Arc<Self> {
        let mut runtime = Self::with_broker(host_id, host, control, broker_endpoint, jwks_url);
        let images = Arc::new(crate::jobs::images::Images::new(
            runtime.host.clone(),
            runtime.control.clone(),
        ));
        let r = Arc::get_mut(&mut runtime).expect("new runtime");
        r.job_resources = images.clone();
        r.image_generations = Some(images);
        runtime
    }

    #[cfg(unix)]
    pub fn publish_job_images(&self, generation: &str, now_ms: u64) -> Result<()> {
        self.image_generations
            .as_ref()
            .context("image manager unavailable")?
            .publish(generation, now_ms)
    }

    #[cfg(unix)]
    fn ready_job_images(&self) -> Result<Vec<String>> {
        let readiness = self.control.per_job_readiness()?;
        ensure!(
            readiness.job_vms_configured,
            "helper job_vms is not configured"
        );
        let maximum = readiness
            .workspace_disk_max_bytes
            .context("helper workspace_disk_max_bytes is not configured")?;
        let host = self.host.lock().expect("host lock");
        let crate::config::HostSettings::PerJob(settings) = &host.settings else {
            bail!("per-job readiness requires per_job mode")
        };
        ensure!(
            maximum >= settings.workspace_disk_cap_bytes,
            "helper workspace_disk_max_bytes is below host workspace_disk_cap_bytes"
        );
        Ok(readiness.published_generations)
    }

    /// Check before recovery or opening ingress, so a misconfigured host cannot
    /// advertise capacity and then reject every job at boot.
    #[cfg(unix)]
    pub fn validate_job_startup(&self) -> Result<()> {
        if !self.per_job() {
            return Ok(());
        }
        {
            let host = self.host.lock().expect("host lock");
            for (id, image) in &host.snapshot.per_job.images {
                if image.current {
                    image
                        .manifest
                        .validate()
                        .with_context(|| format!("invalid active job image {id}"))?;
                }
            }
        }
        let published = self.ready_job_images()?;
        ensure!(
            self.image_generations.is_some(),
            "per-job image manager unavailable"
        );
        let host = self.host.lock().expect("host lock");
        let active = host
            .snapshot
            .per_job
            .images
            .iter()
            .find(|(_, image)| {
                image.current && !image.pending && !image.deleting && image.artifacts_ready
            })
            .map(|(id, _)| id);
        let active = active.context(
            "no active job image generation; run motor-host select-job-images while stopped",
        )?;
        ensure!(published.contains(active), "active job image generation {active} is no longer published and verified by the helper");
        Ok(())
    }

    #[cfg(unix)]
    pub fn prepare_job_startup(&self) -> Result<()> {
        self.validate_job_startup()?;
        if self.per_job() {
            let root = self
                .host
                .lock()
                .expect("host lock")
                .journal_directory()
                .context("per-job runtime requires a journal directory")?;
            // Assignments reserve exclusive spool files; create their shared
            // parent before recovery or a first admission can open one.
            std::fs::create_dir_all(root.join("job-spool"))
                .context("create per-job upload spool directory")?;
        }
        Ok(())
    }

    /// Bootstrap only. Later rollouts use the running admin publication path;
    /// a stale offline command must not change an established active generation.
    #[cfg(unix)]
    pub fn select_initial_job_images(&self, generation: &str, now_ms: u64) -> Result<()> {
        self.select_job_images(generation, false, now_ms)
    }

    /// Bootstrap after an earlier per-job period on this host. A host switched
    /// back to tenant mode keeps the generation it last ran as current, but
    /// nothing uses it while the host is in tenant mode, so switching into
    /// per-job mode again may name a newer one. The old generation is replaced
    /// only while no unfinished job or recovery holds it; the image manager
    /// collects it afterwards like any superseded generation.
    #[cfg(unix)]
    pub fn select_job_images_replacing_idle(&self, generation: &str, now_ms: u64) -> Result<()> {
        self.select_job_images(generation, true, now_ms)
    }

    #[cfg(unix)]
    fn select_job_images(&self, generation: &str, replace_idle: bool, now_ms: u64) -> Result<()> {
        ensure!(self.per_job(), "select-job-images requires per_job mode");
        motor_vm_helper::images::validate_generation(generation)?;
        let published = self.ready_job_images()?;
        ensure!(
            published.iter().any(|id| id == generation),
            "job image generation {generation} is not published and verified by the helper"
        );
        {
            let host = self.host.lock().expect("host lock");
            if let Some((active, _)) = host
                .snapshot
                .per_job
                .images
                .iter()
                .find(|(_, image)| image.current)
            {
                if active == generation {
                    return Ok(());
                }
                ensure!(replace_idle, "an active job image generation already exists; use the running publish_job_images admin command for rollouts");
                ensure!(
                    !host.job_image_generation_held(active),
                    "active job image generation {active} is still held by an unfinished job or recovery"
                );
            }
        }
        self.publish_job_images(generation, now_ms)
    }
    /// Inject storage and image managers, for example for an isolated test runtime.
    #[cfg(unix)]
    pub fn with_job_resources(
        host_id: String,
        host: Host,
        control: Arc<dyn Control>,
        resources: Arc<dyn crate::jobs::Resources>,
    ) -> Arc<Self> {
        let mut runtime = Self::new(host_id, host, control);
        Arc::get_mut(&mut runtime)
            .expect("new runtime")
            .job_resources = resources;
        runtime
    }
    pub fn new(host_id: String, host: Host, control: Arc<dyn Control>) -> Arc<Self> {
        Self::with_broker(
            host_id,
            host,
            control,
            motor_lease::ISSUER.into(),
            motor_lease::JWKS_URL.into(),
        )
    }
    /// A host that trusts tokens from `broker_endpoint`, whose keys are served
    /// at `jwks_url`. Production uses the real broker; qualification points
    /// this at a loopback fake broker.
    pub fn with_broker(
        host_id: String,
        host: Host,
        control: Arc<dyn Control>,
        broker_endpoint: String,
        jwks_url: String,
    ) -> Arc<Self> {
        Self::build(
            host_id,
            host,
            control,
            broker_endpoint,
            jwks_url,
            #[cfg(unix)]
            None,
        )
    }
    /// An in-sandbox endpoint for the real broker that reads its sandbox
    /// identity fresh for each connection.
    #[cfg(unix)]
    pub(crate) fn with_identity(
        host_id: String,
        host: Host,
        control: Arc<dyn Control>,
        sandbox_identity: Option<crate::sandbox::IdentityFile>,
    ) -> Arc<Self> {
        Self::build(
            host_id,
            host,
            control,
            motor_lease::ISSUER.into(),
            motor_lease::JWKS_URL.into(),
            sandbox_identity,
        )
    }
    fn build(
        host_id: String,
        mut host: Host,
        control: Arc<dyn Control>,
        broker_endpoint: String,
        jwks_url: String,
        #[cfg(unix)] sandbox_identity: Option<crate::sandbox::IdentityFile>,
    ) -> Arc<Self> {
        host.set_job_storage(control.clone());
        let tenant_operations = host
            .tenants
            .values()
            .map(|tenant| (tenant.tenant.clone(), Arc::new(Mutex::new(()))))
            .collect();
        let host = Arc::new(HostMutex::new(host));
        Arc::new(Self {
            write_block_operation: Mutex::new(()),
            #[cfg(unix)]
            job_resolvers: Arc::new(RwLock::new(Vec::new())),
            #[cfg(unix)]
            job_resources: Arc::new(crate::jobs::Unavailable),
            #[cfg(unix)]
            image_generations: None,
            #[cfg(unix)]
            job_stops: Mutex::new(BTreeMap::new()),
            #[cfg(unix)]
            helper_stopped_jobs: Mutex::new(Default::default()),
            #[cfg(unix)]
            finished_jobs: Mutex::new(Default::default()),
            #[cfg(unix)]
            job_exits: Mutex::new(None),
            #[cfg(unix)]
            job_adoptions: Mutex::new(BTreeMap::new()),
            #[cfg(unix)]
            overdue_setups: Default::default(),
            #[cfg(unix)]
            job_launches: Mutex::new(BTreeMap::new()),
            #[cfg(unix)]
            job_recoveries: Mutex::new(BTreeMap::new()),
            #[cfg(unix)]
            job_balloon: Mutex::new(Default::default()),
            #[cfg(unix)]
            job_streams: Mutex::new(BTreeMap::new()),
            broker_endpoint,
            jwks_url,
            host_id,
            host,
            keys: RwLock::new(KeySet::default()),
            control,
            event_workers: Mutex::new(BTreeSet::new()),
            terminal_workers: Mutex::new(BTreeSet::new()),
            withdrawal_workers: Mutex::new(BTreeSet::new()),
            lost_diagnostic_jobs: Mutex::new(BTreeMap::new()),
            tenant_operations,
            removal_workers: Mutex::new(BTreeSet::new()),
            start_retry_workers: Mutex::new(BTreeSet::new()),
            last_key_refresh: Mutex::new(0),
            fetch_keys: AtomicBool::new(false),
            #[cfg(unix)]
            sandbox_identity,
        })
    }
    fn sandboxed(&self) -> bool {
        #[cfg(unix)]
        {
            self.sandbox_identity.is_some()
        }
        #[cfg(windows)]
        {
            false
        }
    }

    #[cfg(windows)]
    fn per_job(&self) -> bool {
        false
    }
    pub fn refresh_keys(&self, minimum_interval_s: u64) {
        if !self.fetch_keys.load(Ordering::Relaxed) {
            return;
        }
        let mut last = self.last_key_refresh.lock().expect("key refresh lock");
        let now = unix_ms() / 1000;
        if now.saturating_sub(*last) < minimum_interval_s {
            return;
        }
        *last = now;
        self.keys
            .write()
            .expect("keys lock")
            .should_refetch("", now);
        let fetched = (|| -> Result<motor_lease::Jwks> {
            Ok(crate::tls::http_client_builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()?
                .get(&self.jwks_url)
                .send()?
                .error_for_status()?
                .json()?)
        })();
        let _ = self
            .keys
            .write()
            .expect("keys lock")
            .refresh(fetched.map_err(|_| AuthError::Auth));
    }
    #[cfg(any(windows, test))]
    pub fn begin_service_stop(&self, now_ms: u64) -> Result<()> {
        let mut host = self.host.lock().expect("host lock");
        host.service_draining = true;
        let heartbeat = host.heartbeat(now_ms, 0, true);
        host.queue_heartbeat(&self.host_id, &heartbeat, now_ms)?;
        Ok(())
    }

    #[cfg(windows)]
    pub fn flush_usage_at_stop(&self, now_ms: u64) -> Result<()> {
        self.host.lock().expect("host lock").billing_tick(now_ms)?;
        Ok(())
    }
    pub fn recover(self: &Arc<Self>) -> Result<()> {
        if self.local_runner() {
            self.host
                .lock()
                .expect("host lock")
                .start_billing(unix_ms())?;
            self.start_events(crate::local_runner::RUNNER_KEY.into());
            return Ok(());
        }
        #[cfg(windows)]
        bail!("Windows motor-host requires local_runner mode");
        #[cfg(unix)]
        {
            self.recover_helper()
        }
    }
    #[cfg(unix)]
    fn recover_helper(self: &Arc<Self>) -> Result<()> {
        let per_job = self.per_job();
        if !per_job {
            let mut host = self.host.lock().expect("host lock");
            if host.snapshot.per_job.tenant_rollback_pending
                || host
                    .snapshot
                    .per_job
                    .disks
                    .values()
                    .any(|disk| !disk.deleted)
            {
                let mut next = host.snapshot.clone();
                next.per_job.tenant_rollback_pending = true;
                next.draining = true;
                host.save(next)?;
            }
        }
        if !self.sandboxed() {
            self.host
                .lock()
                .expect("host lock")
                .start_billing(unix_ms())?;
        }
        if per_job {
            return self.recover_jobs();
        }
        if self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .tenant_rollback_pending
        {
            return self.rollback_tenants();
        }
        let tenants: Vec<_> = self
            .host
            .lock()
            .expect("host lock")
            .tenants
            .values()
            .map(|t| t.tenant.clone())
            .collect();
        for tenant in tenants {
            let needs_start = match self.control.adopt(&tenant) {
                Ok(running) => running,
                // Pending intent deliberately hides the interim VM from adopt.
                // Finish its cold-start handshake before startup advertises it.
                Err(error)
                    if error
                        .downcast_ref::<crate::helper::StartRefused>()
                        .is_some() =>
                {
                    true
                }
                Err(error) => return Err(error),
            };
            if needs_start {
                if let Err(error) = self.ensure(&tenant) {
                    tracing::error!(tenant, detail = %format!("{error:#}"), "tenant_recovery_pending");
                }
            } else {
                self.host
                    .lock()
                    .expect("host lock")
                    .lose_tenant(&tenant, unix_ms())?;
            }
        }
        Ok(())
    }
    pub fn authenticate(
        &self,
        token: &str,
        jwk: &motor_lease::RequesterJwk,
        now_s: u64,
    ) -> Result<Claims, AuthRefusal> {
        let refuse = |check| AuthRefusal {
            error: Error::Refused(Refusal::Auth),
            check,
            jti: None,
        };
        #[cfg(unix)]
        let identity = self
            .sandbox_identity
            .as_ref()
            .map(|file| file.read())
            .transpose()
            .map_err(|_| refuse("identity"))?;
        #[cfg(unix)]
        let audience = identity
            .as_deref()
            .map(crate::sandbox::audience)
            .unwrap_or_else(|| self.host_id.clone());
        #[cfg(windows)]
        let audience = self.host_id.clone();
        let keys = self.keys.read().expect("keys lock");
        // A token is accepted for either purpose. Try `attach` only when the run
        // check failed on purpose alone; any other failure applies to both, and
        // reporting the attach attempt would wrongly name `purpose`.
        let local = self.local_runner();
        let check = if local {
            motor_lease::check_fixed_vm_token
        } else {
            check_token
        };
        let claims = check(token, &keys, &audience, None, Purpose::Run, now_s)
            .or_else(|refusal| {
                if refusal.check == "purpose" {
                    check(token, &keys, &audience, None, Purpose::Attach, now_s)
                } else {
                    Err(refusal)
                }
            })
            .map_err(|refusal| AuthRefusal {
                error: Error::Refused(if refusal.error == AuthError::Expired {
                    Refusal::Expired
                } else {
                    Refusal::Auth
                }),
                check: refusal.check,
                jti: refusal.jti,
            })?;
        let refuse = |check| AuthRefusal {
            jti: Some(claims.jti.clone()),
            ..refuse(check)
        };
        uuid::Uuid::parse_str(&claims.jti).map_err(|_| refuse("jti"))?;
        if local {
            bind_requester(&claims, jwk).map_err(|_| refuse("requester_key"))?;
            let host = self.host.lock().expect("host lock");
            let settings = host.settings.local_runner().expect("local runner mode");
            if !settings.accounts.contains(&claims.sub) {
                return Err(refuse("account"));
            }
            if claims.platform != settings.platform.as_str() {
                return Err(refuse("platform"));
            }
            let status = host
                .local_runner_status
                .as_ref()
                .ok_or_else(|| AuthRefusal {
                    error: Error::Refused(Refusal::Capacity),
                    ..refuse("capacity")
                })?;
            if claims.vcpus != status.vm_vcpus {
                return Err(refuse("vcpus"));
            }
            if claims.mem_mib > status.vm_memory_mib {
                return Err(refuse("mem_mib"));
            }
            return Ok(claims);
        }
        if claims.platform != "linux-x64" {
            return Err(refuse("platform"));
        }
        #[cfg(unix)]
        if identity
            .as_ref()
            .is_some_and(|id| claims.placement.vm.as_ref() != Some(id))
        {
            return Err(refuse("placement_vm"));
        }
        bind_requester(&claims, jwk).map_err(|_| refuse("requester_key"))?;
        if motor_lease::memory_limit_mib(&claims).is_none() {
            return Err(refuse("mem_burst_mib"));
        }
        if self.per_job() {
            if uuid::Uuid::parse_str(&claims.jti)
                .map(|id| id.to_string())
                .ok()
                .as_deref()
                != Some(&claims.jti)
            {
                return Err(refuse("jti"));
            }
            if claims.workspace_key_hash.is_none() {
                return Err(refuse("workspace_key_hash"));
            }
            return Ok(claims);
        }
        self.probe_storage();
        let host = self.host.lock().expect("host lock");
        let tenant = host.binding(&claims).map_err(|error| AuthRefusal {
            error,
            ..refuse("binding")
        })?;
        // Accept broker formulas even before a capacity probe. Other sizes
        // require the placed tenant's ceiling, and a known ceiling bounds all sizes.
        let retained = claims.mem_mib == motor_lease::job_memory_mib(claims.vcpus)
            || claims.mem_mib == motor_lease::memory_max_mib(claims.vcpus)
            || claims.mem_mib == motor_lease::first_party_default_mem_mib(claims.vcpus);
        if !self.sandboxed()
            && host
                .stated_memory_ceiling_mib(tenant)
                .map_or(!retained, |ceiling| claims.mem_mib > ceiling)
        {
            return Err(refuse("mem_mib"));
        }
        Ok(claims)
    }
    #[cfg(unix)]
    fn ensure(self: &Arc<Self>, tenant: &str) -> Result<()> {
        self.ensure_at(tenant, unix_ms())
    }
    fn ensure_at(self: &Arc<Self>, tenant: &str, now_ms: u64) -> Result<()> {
        let operations = self.tenant_operations(tenant)?;
        let _operation = operations.lock().expect("tenant operations lock");
        self.ensure_locked(tenant, now_ms)?;
        self.start_events(tenant.to_owned());
        Ok(())
    }
    /// Measures the capacity file and free bytes on the host storage
    /// filesystem and moves the storage refusal latch. Runs before every
    /// admission and every heartbeat; a host that does not enforce the
    /// refusal skips the I/O.
    pub fn probe_storage(&self) {
        self.probe_storage_at(unix_ms());
    }

    fn local_runner(&self) -> bool {
        self.host
            .lock()
            .expect("host lock")
            .settings
            .local_runner()
            .is_some()
    }

    fn read_local_runner_status(&self) -> Result<crate::local_runner::Status> {
        let status = self
            .control
            .admin(crate::local_runner::RUNNER_KEY, &json!({"op":"status"}))
            .and_then(crate::local_runner::Status::from_reply);
        if let Err(error) = &status {
            tracing::warn!(error = %format_args!("{error:#}"), "local_runner_status_unavailable");
        }
        status
    }

    pub(crate) fn sample_local_runner(&self) {
        let status = self.read_local_runner_status();
        self.host.lock().expect("host lock").local_runner_status = status.ok();
    }

    pub(crate) fn probe_storage_at(&self, now_ms: u64) {
        let storage_enforced = {
            let host = self.host.lock().expect("host lock");
            host.settings.local_runner().is_none() && host.storage_enforced()
        };
        if !storage_enforced {
            return;
        }
        let capacity = self
            .control
            .capacity()
            .map_err(|error| format!("{error:#}"));
        let free = self
            .control
            .available_bytes()
            .map_err(|error| format!("{error:#}"));
        let settings = self.host.lock().expect("host lock").settings.clone();
        if let crate::config::HostSettings::PerJob(settings) = settings {
            let sample = (|| -> Result<_> {
                capacity.as_ref().map_err(|e| anyhow::anyhow!(e.clone()))?;
                settings.validate_cpus(self.control.online_cpus()?)?;
                let available_mem_mib = self.control.host_available_mib()?;
                let job_vm_memory = self.control.job_vm_memory()?;
                Ok((
                    crate::state::jobs::HostResources {
                        // Use the caller's observation clock so probe I/O does
                        // not make the sample appear too new to concurrent
                        // callers whose clocks were captured slightly earlier.
                        at_ms: now_ms,
                        available_mem_mib,
                        job_vm_headroom_mib: job_vm_memory.headroom_mib,
                        vcpu_ceiling: settings.vcpu_ceiling,
                        permit_budget: settings.permit_budget,
                    },
                    job_vm_memory.file_mib,
                ))
            })();
            let mut host = self.host.lock().expect("host lock");
            match sample {
                Ok((sample, file_mib)) => {
                    host.record_host_resources(sample);
                    host.job_vm_file_mib = file_mib;
                }
                Err(error) => host.host_resources_unavailable(&format!("{error:#}")),
            }
        }
        self.host
            .lock()
            .expect("host lock")
            .observe_storage(capacity, free);
    }
    /// Starts every start-refused tenant whose retry is due, one at a time,
    /// and returns the first failure. The tick runs the same retries on their
    /// own threads.
    pub fn retry_refused_starts(self: &Arc<Self>, now_ms: u64) -> Result<()> {
        let due = self
            .host
            .lock()
            .expect("host lock")
            .start_retries_due(now_ms);
        let mut failure = None;
        for tenant in due {
            if let Err(error) = self.ensure_at(&tenant, now_ms) {
                failure.get_or_insert(error.context(format!("retry start of tenant {tenant}")));
            }
        }
        failure.map_or(Ok(()), Err)
    }
    /// Tenants that are neither ready nor removed. In a sandbox, where the
    /// broker owns the VM and nothing suspends it, such a tenant is one whose
    /// recovery failed: until it is ready, no job can be admitted.
    #[cfg(unix)]
    pub(crate) fn recovery_pending(&self) -> Vec<String> {
        let host = self.host.lock().expect("host lock");
        self.tenant_operations
            .keys()
            .filter(|tenant| !host.is_removed(tenant) && !host.is_ready(tenant))
            .cloned()
            .collect()
    }
    /// Repeats startup recovery for every tenant [`Self::recovery_pending`]
    /// names, returning the first failure. Startup recovers only once, and in
    /// a sandbox whose readiness is withdrawn no admission arrives to retry.
    #[cfg(unix)]
    pub(crate) fn retry_recovery(self: &Arc<Self>) -> Result<()> {
        let mut failure = None;
        for tenant in self.recovery_pending() {
            if let Err(error) = self.ensure(&tenant) {
                failure.get_or_insert(error.context(format!("recover tenant {tenant}")));
            }
        }
        failure.map_or(Ok(()), Err)
    }
    pub(crate) fn tenant_operations(&self, tenant: &str) -> Result<Arc<Mutex<()>>> {
        self.tenant_operations
            .get(tenant)
            .cloned()
            .context("unknown tenant operations")
    }
    fn ensure_locked(&self, tenant: &str, now_ms: u64) -> Result<()> {
        let (ready, generation) = {
            let host = self.host.lock().expect("host lock");
            ensure!(
                !host.is_suspending(tenant),
                Error::Refused(Refusal::Capacity)
            );
            // Two exhausted recovery budgets need operator attention, not
            // another identical check on every automatic wake.
            ensure!(
                !host.recovery_stuck(tenant),
                Error::Refused(Refusal::HostFull)
            );
            // A start the helper refused is not asked for again before its
            // retry time, whoever asks: at most one start attempt a minute.
            if host
                .start_retry_at(tenant)
                .is_some_and(|retry_at| now_ms < retry_at)
            {
                return Err(Error::Refused(Refusal::HostFull).into());
            }
            (
                host.is_ready(tenant),
                host.snapshot
                    .vms
                    .get(tenant)
                    .and_then(|v| v.initialized_generation),
            )
        };
        if !ready {
            self.host.lock().expect("host lock").start_pending(tenant);
            tracing::info!(tenant, initialized_generation = ?generation, "tenant_wake_started");
            let generation = self.control.wake(tenant, generation).map_err(|error| {
                {
                    let mut host = self.host.lock().expect("host lock");
                    if let Some(timeout) = error.downcast_ref::<crate::helper::RecoveryTimeout>() {
                        host.recovery_timed_out(tenant, timeout.clone(), unix_ms());
                        let failure = host.recovery_failure(tenant).expect("recorded timeout");
                        let stuck = failure.stuck;
                        tracing::error!(
                            tenant,
                            step = timeout.step,
                            elapsed_ms = timeout.elapsed_ms,
                            attempts = failure.attempts,
                            stuck,
                            "tenant_recovery_timeout"
                        );
                        if stuck {
                            tracing::error!(
                                tenant,
                                step = timeout.step,
                                elapsed_ms = timeout.elapsed_ms,
                                attempts = failure.attempts,
                                "tenant_recovery_stuck"
                            );
                        }
                        host.start_refused(
                            tenant,
                            if stuck {
                                "tenant_recovery_stuck"
                            } else {
                                "tenant_recovery_timeout"
                            },
                            now_ms,
                        );
                        host.start_attempt_failed(tenant);
                        return Error::Refused(Refusal::HostFull);
                    }
                    host.clear_recovery_timeouts(tenant);
                }
                if let Some(refused) = error.downcast_ref::<crate::helper::StartRefused>() {
                    // A policy refusal is host capacity, not a fault: the
                    // lease ends before Run as retryable host_full, and the
                    // tenant advertises nothing until a start succeeds.
                    tracing::error!(
                        tenant,
                        case = refused.case,
                        detail = refused.message,
                        retry_in_ms = crate::state::START_RETRY_MS,
                        "tenant_start_refused"
                    );
                    let mut host = self.host.lock().expect("host lock");
                    host.start_refused(tenant, &refused.case, now_ms);
                    host.start_attempt_failed(tenant);
                    return Error::Refused(Refusal::HostFull);
                }
                {
                    // A failed or unreadable handshake cannot establish that
                    // activation finished. Keep capacity withdrawn and retry
                    // even when the failure was not a typed helper refusal.
                    let mut host = self.host.lock().expect("host lock");
                    host.start_refused(tenant, "initialization", now_ms);
                    host.start_attempt_failed(tenant);
                }
                tracing::error!(tenant, detail=%error, "tenant_recovery_or_initialization_failed");
                error
                    .downcast_ref::<Error>()
                    .and_then(|error| match error {
                        Error::Refused(reason) => Some(Error::Refused(*reason)),
                        _ => None,
                    })
                    .unwrap_or(Error::Refused(Refusal::InternalFailure))
            })?;
            tracing::info!(tenant, generation, "tenant_wake_ready");
            let mut host = self.host.lock().expect("host lock");
            host.clear_recovery_timeouts(tenant);
            host.guest_ready(tenant, generation)?;
        }
        let update = self
            .host
            .lock()
            .expect("host lock")
            .quota_update(tenant, unix_ms())?;
        if let Some(update) = update {
            self.apply_quota_locked(&update)?;
        }
        Ok(())
    }
    /// Re-attaches the guest even when it is running, which also lowers the
    /// VM's CPU quota to the idle one vCPU. The host state is then told the
    /// guest is ready again, which clears its applied quota, so the
    /// lease-derived quota is written back at once. Without that the VM stays
    /// at one vCPU until the lease count changes: on 11 Nov 2026 a busy ovh-1
    /// ran at one vCPU for 26 minutes. The caller owns the tenant operation
    /// lock.
    fn reinitialize_locked(&self, tenant: &str) -> Result<()> {
        let generation = self.control.wake(tenant, None)?;
        self.host
            .lock()
            .expect("host lock")
            .guest_ready(tenant, generation)?;
        let update = self
            .host
            .lock()
            .expect("host lock")
            .quota_update(tenant, unix_ms())?;
        if let Some(update) = update {
            self.apply_quota_locked(&update)?;
        }
        Ok(())
    }
    pub(crate) fn apply_quota(&self, requested: QuotaUpdate) -> Result<()> {
        let operations = self.tenant_operations(&requested.tenant)?;
        let _operation = operations.lock().expect("tenant operations lock");
        self.apply_quota_locked(&requested)
    }
    // The caller owns this tenant's operation lock. Generation numbers order
    // host-side work, not disk generations or extra privileged RPC arguments.
    fn apply_quota_locked(&self, requested: &QuotaUpdate) -> Result<()> {
        loop {
            let update = self
                .host
                .lock()
                .expect("host lock")
                .quota_update(&requested.tenant, unix_ms())?;
            let Some(update) = update else {
                return Ok(());
            };
            ensure!(
                update.generation >= requested.generation,
                "quota generation regressed"
            );
            tracing::info!(
                tenant = update.tenant,
                vcpus = update.vcpus,
                generation = update.generation,
                "tenant_quota_requested"
            );
            self.control.quota(&update.tenant, update.vcpus).map_err(|error| {
                tracing::error!(tenant = update.tenant, vcpus = update.vcpus, detail = %error, "tenant_quota_failed");
                Error::Refused(Refusal::InternalFailure)
            })?;
            tracing::info!(
                tenant = update.tenant,
                vcpus = update.vcpus,
                generation = update.generation,
                "tenant_quota_applied"
            );
            self.host.lock().expect("host lock").quota_applied(&update);
        }
    }
    fn start_events(self: &Arc<Self>, tenant: String) {
        if !self
            .event_workers
            .lock()
            .expect("workers lock")
            .insert(tenant.clone())
        {
            return;
        }
        let local = self.local_runner();
        let runtime = self.clone();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        std::thread::spawn(move || {
            let _dispatch = tracing::dispatcher::set_default(&dispatch);
            let mut failed = false;
            loop {
                if !local && !runtime.host.lock().expect("host lock").is_ready(&tenant) {
                    let operations = runtime
                        .tenant_operations(&tenant)
                        .expect("registered tenant");
                    let _operation = operations.lock().expect("tenant operations lock");
                    // Retire under the wake operation's lock so a concurrent
                    // wake cannot miss starting its lifecycle reader.
                    if !runtime.host.lock().expect("host lock").is_ready(&tenant) {
                        runtime
                            .event_workers
                            .lock()
                            .expect("workers lock")
                            .remove(&tenant);
                        return;
                    }
                }
                let mut step = "connect";
                let result = (|| -> Result<()> {
                    let mut stream = if local {
                        runtime.control.relay(&tenant, 53)?
                    } else {
                        let operations = runtime.tenant_operations(&tenant)?;
                        let _operation = operations.lock().expect("tenant operations lock");
                        let available = {
                            let host = runtime.host.lock().expect("host lock");
                            host.is_ready(&tenant) && !host.is_suspending(&tenant)
                        };
                        ensure!(available, "tenant stopped or suspending");
                        runtime.control.relay(&tenant, 53)?
                    };
                    runtime
                        .host
                        .lock()
                        .expect("host lock")
                        .events_connected(&tenant, Some(unix_ms()));
                    let mut observation = LifecycleStream::default();
                    let mut initial_local_read = local;
                    let mut recovered = || {
                        if std::mem::take(&mut failed) {
                            tracing::info!(tenant, "tenant_lifecycle_channel_recovered");
                        }
                    };
                    loop {
                        let frame = if std::mem::take(&mut initial_local_read) {
                            step = "read_initial";
                            read_local_lifecycle_start(&mut stream)?
                        } else {
                            step = "read";
                            read_json(&mut stream)?
                        };
                        step = "decode";
                        if observation.boundary(&frame)? {
                            recovered();
                            continue;
                        }
                        // Optional memory telemetry must not interrupt sequenced
                        // lifecycle delivery or change its acknowledgments.
                        if frame["type"] == "memory_sample" {
                            continue;
                        }
                        ensure!(frame["type"] == "event", "invalid lifecycle frame");
                        let event: motor_protocol::TenantEvent = serde_json::from_value(frame)?;
                        step = "process_event";
                        if let Some(phase) = &event.setup {
                            tracing::info!(tenant, jti = ?event.jti, phase = phase.phase,
                                finished = phase.finished, elapsed_ms = phase.elapsed_ms,
                                replay = !observation.is_live(event.event_seq), "tenant_setup_phase");
                        }
                        #[cfg(unix)]
                        runtime.observe_overdue_setup(&tenant, &event, unix_ms());
                        let metrics = (!local)
                            .then(|| runtime.control.metrics(&tenant).ok())
                            .flatten();
                        let update = {
                            let mut host = runtime.host.lock().expect("host lock");
                            host.event_observed(
                                &tenant,
                                &event,
                                unix_ms(),
                                observation.is_live(event.event_seq),
                            )?;
                            if let Some(metrics) = metrics {
                                host.sample(&tenant, metrics)?;
                            }
                            host.billing_tick(unix_ms())?;
                            if local {
                                None
                            } else {
                                host.quota_update(&tenant, unix_ms())?
                            }
                        };
                        if let Some(update) = update {
                            runtime.apply_quota(update)?;
                        }
                        step = "ack";
                        write_json(
                            &mut stream,
                            &json!({"type":"ack", "event_seq":event.event_seq}),
                        )?;
                        recovered();
                    }
                })();
                runtime
                    .host
                    .lock()
                    .expect("host lock")
                    .events_connected(&tenant, None);
                if let Err(error) = result {
                    if !failed {
                        let cause = if step == "read_initial"
                            && error
                                .downcast_ref::<std::io::Error>()
                                .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut)
                        {
                            "no lifecycle boundary within 5 s; another host process may own the runner's event subscription".to_owned()
                        } else if local && step == "connect" {
                            // Local connection errors describe the socket or peer check.
                            format!("{error:#}")
                        } else {
                            describe_close(&error).cause
                        };
                        tracing::warn!(tenant, step, cause, "tenant_lifecycle_channel_failed");
                        failed = true;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        });
    }
    pub fn tick(self: &Arc<Self>, now_ms: u64) -> Result<()> {
        #[cfg(unix)]
        if self.per_job() {
            return self.tick_jobs(now_ms);
        }
        let local = self.local_runner();
        if !self.sandboxed() {
            self.fetch_detached_terminals();
        }
        let (cancels, quotas, candidates, diagnostics) = {
            let mut host = self.host.lock().expect("host lock");
            let unsettled: Vec<_> = host
                .snapshot
                .leases
                .iter()
                .filter(|(_, lease)| lease.state == LeaseState::Started)
                .map(|(job, _)| job.clone())
                .collect();
            host.billing_tick(now_ms)?;
            self.withdrawal_workers
                .lock()
                .expect("withdrawal workers")
                .retain(|job| {
                    host.snapshot.leases.get(job).is_some_and(|lease| {
                        lease.state == LeaseState::Admitted
                            && host
                                .snapshot
                                .vms
                                .get(&lease.tenant)
                                .is_some_and(|vm| vm.stop_pending)
                    })
                });
            self.lost_diagnostic_jobs
                .lock()
                .expect("lost diagnostic jobs")
                .retain(|tenant, _| {
                    host.snapshot
                        .vms
                        .get(tenant)
                        .is_some_and(|vm| vm.stop_pending)
                });
            let mut diagnostics: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();
            for job in unsettled {
                if host
                    .snapshot
                    .billing
                    .get(&job)
                    .is_some_and(|billing| billing.host_settled)
                {
                    let lease = &host.snapshot.leases[&job];
                    diagnostics
                        .entry(lease.tenant.clone())
                        .or_default()
                        .push((job, lease.started_at_ms.unwrap_or(now_ms) / 1000));
                }
            }
            let cancels = host.expire(now_ms)?;
            host.retention_tick(now_ms)?;
            let mut quotas = Vec::new();
            let mut candidates = Vec::new();
            for tenant in self.tenant_operations.keys().filter(|_| !local) {
                if host.is_removed(tenant) {
                    continue;
                }
                if let Some(update) = host.quota_update(tenant, now_ms)? {
                    quotas.push(update);
                }
                if !self.sandboxed() && host.suspend_candidate(tenant, now_ms) {
                    candidates.push(tenant.clone());
                }
            }
            (cancels, quotas, candidates, diagnostics)
        };
        for (tenant, jobs) in diagnostics {
            let jobs = {
                let mut selected = self
                    .lost_diagnostic_jobs
                    .lock()
                    .expect("lost diagnostic jobs");
                let selected = selected.entry(tenant.clone()).or_default();
                jobs.into_iter()
                    .filter(|(job, _)| {
                        selected.len() < crate::lost_diagnostics::MAX_JOBS
                            && selected.insert(job.clone())
                    })
                    .collect::<Vec<_>>()
            };
            if !jobs.is_empty() {
                crate::lost_diagnostics::spawn(self.control.clone(), tenant, jobs);
            }
        }
        let mut failure = None;
        for (tenant, job) in cancels {
            let withdrawal = {
                let host = self.host.lock().expect("host lock");
                host.snapshot
                    .leases
                    .get(&job)
                    .filter(|lease| {
                        lease.state == LeaseState::Admitted
                            && host
                                .snapshot
                                .vms
                                .get(&lease.tenant)
                                .is_some_and(|vm| vm.stop_pending)
                    })
                    .cloned()
            };
            if let Some(lease) = withdrawal {
                self.withdraw_for_restart(job, lease);
                continue;
            }
            let result = (|| -> Result<()> {
                let reply = self.admin(&tenant, &json!({"op":"cancel", "job_id":job}))?;
                ensure!(reply["ok"] == true, "guest cancel refused");
                self.host
                    .lock()
                    .expect("host lock")
                    .cancel_delivered(&job)?;
                Ok(())
            })();
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        for update in quotas {
            if let Err(error) = self.apply_quota(update) {
                failure.get_or_insert(error);
            }
        }
        let checks = self.host.lock().expect("host lock").lost_checks_due(now_ms);
        for (tenant, job) in checks {
            let runtime = self.clone();
            std::thread::spawn(move || {
                // Read-only inspection uses the existing guest agent channel without
                // holding admission or tenant-operation locks while the guest replies.
                let reply = runtime
                    .control
                    .admin(&tenant, &json!({"op":"job_status", "job_id":job}));
                let reply = match reply {
                    Ok(reply) => reply,
                    Err(error) => {
                        tracing::warn!(job_id = job, tenant, detail = %error,
                            "lost_guest_check_failed");
                        Value::Null
                    }
                };
                runtime
                    .host
                    .lock()
                    .expect("host lock")
                    .lost_check_reply(&job, reply, unix_ms());
            });
        }
        if local {
            return failure.map_or(Ok(()), Err);
        }
        let stops = self.host.lock().expect("host lock").stops_due();
        for tenant in stops {
            let operations = self.tenant_operations(&tenant)?;
            let _operation = operations.lock().expect("tenant operations lock");
            if self
                .host
                .lock()
                .expect("host lock")
                .begin_pending_stop(&tenant)
            {
                tracing::info!(tenant, "tenant_pending_stop_released");
                let result = self.control.stop(&tenant).and_then(|()| {
                    self.host
                        .lock()
                        .expect("host lock")
                        .stopped(&tenant)
                        .map_err(Into::into)
                });
                if let Err(error) = result {
                    self.host
                        .lock()
                        .expect("host lock")
                        .stop_attempt_failed(&tenant)?;
                    return Err(error);
                }
                self.lost_diagnostic_jobs
                    .lock()
                    .expect("lost diagnostic jobs")
                    .remove(&tenant);
            }
        }
        // A start can take minutes, so each due retry of a start-refused
        // tenant runs on its own thread, at most one per tenant at a time.
        let retries = self
            .host
            .lock()
            .expect("host lock")
            .start_retries_due(now_ms);
        for tenant in retries {
            if !self
                .start_retry_workers
                .lock()
                .expect("start retry workers")
                .insert(tenant.clone())
            {
                continue;
            }
            let runtime = self.clone();
            std::thread::spawn(move || {
                if let Err(error) = runtime.ensure_at(&tenant, now_ms) {
                    tracing::warn!(tenant, detail = %format!("{error:#}"), "tenant_start_retry_failed");
                }
                runtime
                    .start_retry_workers
                    .lock()
                    .expect("start retry workers")
                    .remove(&tenant);
            });
        }
        self.start_removals(now_ms)?;
        if !candidates.is_empty() {
            match self.control.available_bytes() {
                Ok(available) => {
                    for tenant in candidates {
                        if let Err(error) = self.suspend_tenant(&tenant, now_ms, available) {
                            failure.get_or_insert(error);
                        }
                    }
                }
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn start_removals(self: &Arc<Self>, now_ms: u64) -> Result<()> {
        // The helper may be slow. Give each tenant or account one worker so
        // removals cannot hold up admission or this tick's other work.
        let due = self.host.lock().expect("host lock").removals_due(now_ms)?;
        for key in due {
            if !self
                .removal_workers
                .lock()
                .expect("removal workers")
                .insert(key.clone())
            {
                continue;
            }
            let runtime = self.clone();
            std::thread::spawn(move || {
                if crate::closure::account_closure_key(&key) {
                    runtime.remove_closed_account(&key, now_ms);
                } else {
                    runtime.remove_closed(&key, now_ms);
                }
                runtime
                    .removal_workers
                    .lock()
                    .expect("removal workers")
                    .remove(&key);
            });
        }
        Ok(())
    }

    fn remove_closed_account(&self, subject: &str, now_ms: u64) {
        let (disks, _jobs): (Vec<_>, Vec<_>) = {
            let host = self.host.lock().expect("host lock");
            if !host.account_removal_ready(subject, now_ms) {
                return;
            }
            let disks = host
                .snapshot
                .per_job
                .disks
                .iter()
                .filter(|(_, disk)| {
                    disk.sub == subject
                        && disk.workspace_deletion_pending()
                        && disk.workspace_deletion_idle()
                })
                .map(|(id, _)| id.clone())
                .collect();
            let jobs = host
                .snapshot
                .per_job
                .executions
                .iter()
                .filter(|(_, execution)| execution.claims.sub == subject)
                .map(|(job, _)| job.clone())
                .collect();
            (disks, jobs)
        };
        let result = (|| -> Result<()> {
            let mut failed = None;
            for id in disks {
                let deletion = self
                    .host
                    .lock()
                    .expect("host lock")
                    .begin_closed_workspace_deletion(subject, &id)?;
                let Some(deletion) = deletion else {
                    continue;
                };
                // The durable intent fences reuse while the helper runs off-lock.
                if let Err(error) = deletion.delete(&*self.control) {
                    failed
                        .get_or_insert_with(|| error.context(format!("delete checkout disk {id}")));
                    continue;
                }
                self.host
                    .lock()
                    .expect("host lock")
                    .finish_workspace_deletion(&deletion)?;
            }
            #[cfg(unix)]
            for job in _jobs {
                if let Err(error) = self.erase_closed_job_replay(&job) {
                    failed.get_or_insert_with(|| error.context(format!("delete job replay {job}")));
                }
            }
            failed.map_or(Ok(()), Err)
        })();
        let mut host = self.host.lock().expect("host lock");
        let recorded = match result {
            Ok(()) => host.finish_account_removal(subject, now_ms),
            Err(error) => host.removal_failed(subject, now_ms, &format!("{error:#}")),
        };
        if let Err(error) = recorded {
            tracing::error!(subject, %error, "tenant_removal_record_failed");
        }
    }

    /// Removes a closed tenant once it is ready: under the tenant's operation
    /// lock (so no wake, suspend or relay setup runs meanwhile) it rechecks
    /// that no lease or connection is open, stops the VM cleanly, and has the
    /// helper quarantine its data and drop its records and network setup.
    /// A failure is recorded with a retry time; see `Host::removal_failed`.
    pub fn remove_closed(&self, tenant: &str, now_ms: u64) {
        let result = (|| -> Result<Option<String>> {
            let operations = self.tenant_operations(tenant)?;
            let _operation = operations.lock().expect("tenant operations lock");
            if !self
                .host
                .lock()
                .expect("host lock")
                .removal_ready(tenant, now_ms)
            {
                return Ok(None);
            }
            self.control.stop(tenant)?;
            self.host.lock().expect("host lock").stopped(tenant)?;
            Ok(Some(self.control.remove(tenant)?))
        })();
        let mut host = self.host.lock().expect("host lock");
        let recorded = match result {
            Ok(Some(quarantine)) => host.tenant_removed(tenant, &quarantine, now_ms),
            Ok(None) => Ok(()),
            Err(error) => host.removal_failed(tenant, now_ms, &format!("{error:#}")),
        };
        if let Err(error) = recorded {
            tracing::error!(tenant, %error, "tenant_removal_record_failed");
        }
    }
    fn withdraw_for_restart(self: &Arc<Self>, job: String, lease: crate::state::Lease) {
        // One attempt per admitted lease; unanswered/ineligible withdrawals keep
        // the original admission deadline rather than treating the job as never started.
        if !self
            .withdrawal_workers
            .lock()
            .expect("withdrawal workers")
            .insert(job.clone())
        {
            return;
        }
        let runtime = self.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<()> {
                let mut stream = runtime.control.relay(&lease.tenant, 52)?;
                stream.set_read_timeout(Some(Duration::from_secs(10)))?;
                stream.set_write_timeout(Some(Duration::from_secs(10)))?;
                let claims = &lease.claims;
                write_json(
                    &mut stream,
                    &json!({"type":"verified_lease", "jti":job,
                    "purpose":"attach", "sub":claims.sub, "vcpus":claims.vcpus,
                    "mem_mib":claims.mem_mib, "platform":claims.platform, "net":claims.net,
                    "max_s":claims.max_s, "exp":unix_ms() / 1000 + 30}),
                )?;
                write_json(
                    &mut stream,
                    &json!({"type":"hello", "protocol_version":1, "started":true}),
                )?;
                loop {
                    let reply = read_json(&mut stream)?;
                    if reply["type"] == "heartbeat" {
                        continue;
                    }
                    ensure!(reply["type"] == "hello", "withdrawal hello refused");
                    break;
                }
                write_json(&mut stream, &json!({"type":"withdraw", "job_id":job}))?;
                loop {
                    let reply = read_json(&mut stream)?;
                    if reply["type"] == "heartbeat" {
                        continue;
                    }
                    ensure!(
                        reply["type"] == "withdraw_reply",
                        "unexpected withdrawal reply"
                    );
                    match reply["outcome"].as_str() {
                        Some("withdrawn") => {
                            runtime
                                .host
                                .lock()
                                .expect("host lock")
                                .restart_withdrawn(&job, unix_ms())?;
                        }
                        Some("started") => {
                            tracing::info!(job_id = job, "restart_withdrawal_ineligible");
                        }
                        _ => anyhow::bail!("unknown withdrawal outcome"),
                    }
                    return Ok(());
                }
            })();
            if let Err(error) = result {
                tracing::warn!(job_id = job, error = %error, "restart_withdrawal_failed");
            }
        });
    }

    fn fetch_detached_terminals(self: &Arc<Self>) {
        let jobs: Vec<_> = {
            let host = self.host.lock().expect("host lock");
            host.snapshot
                .leases
                .iter()
                .filter(|(job, l)| {
                    l.state == LeaseState::Ended
                        && !host.snapshot.zero_usage.contains_key(job)
                        && host
                            .snapshot
                            .billing
                            .get(job)
                            .is_none_or(|b| b.terminal.is_none())
                })
                .map(|(job, l)| (job.clone(), l.clone()))
                .collect()
        };
        for (job, lease) in jobs {
            if !self
                .terminal_workers
                .lock()
                .expect("terminal workers")
                .insert(job.clone())
            {
                continue;
            }
            let runtime = self.clone();
            std::thread::spawn(move || {
                let result = (|| -> Result<()> {
                    // This host-CID-only attach reads the runner's real result;
                    // it neither admits a run nor reserves another CPU share.
                    let mut stream = runtime.control.relay(&lease.tenant, 52)?;
                    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
                    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
                    let c = &lease.claims;
                    let mut frame = relay_lease(c, lease.tenant == crate::local_runner::RUNNER_KEY);
                    frame["purpose"] = json!(Purpose::Attach);
                    write_json(&mut stream, &frame)?;
                    write_json(
                        &mut stream,
                        &json!({"type":"hello", "protocol_version":1, "started":true}),
                    )?;
                    write_json(
                        &mut stream,
                        &json!({"type":"attach", "job_id":job, "from_seq":lease.highest_seq.saturating_add(1)}),
                    )?;
                    loop {
                        let frame = read_json(&mut stream)?;
                        if frame["type"] == "terminal" {
                            let metrics = runtime.control.metrics(&lease.tenant).ok();
                            let mut host = runtime.host.lock().expect("host lock");
                            if let Some(metrics) = metrics {
                                host.sample(&lease.tenant, metrics)?;
                            }
                            host.receive_terminal_observed(&job, frame, unix_ms(), false)?;
                            return Ok(());
                        }
                    }
                })();
                if result.is_err() {
                    tracing::warn!(jti = job, "terminal_fetch_retry");
                }
                runtime
                    .terminal_workers
                    .lock()
                    .expect("terminal workers")
                    .remove(&job);
            });
        }
    }
    fn suspend_tenant(&self, tenant: &str, now_ms: u64, available_bytes: u64) -> Result<()> {
        let operations = self.tenant_operations(tenant)?;
        if !self
            .host
            .lock()
            .expect("host lock")
            .begin_suspend(tenant, now_ms, available_bytes)
        {
            return Ok(());
        }
        let _operation = operations.lock().expect("tenant operations lock");
        {
            let mut host = self.host.lock().expect("host lock");
            if !host.suspend_still_idle(tenant) {
                host.finish_suspend(tenant, false);
                return Ok(());
            }
        }
        let result = self.control.suspend(tenant);
        let mut host = self.host.lock().expect("host lock");
        let still_idle = host.finish_suspend(tenant, result.is_ok());
        if let Err(error) = &result {
            // A failed create may have required killing the VMM. Reconcile via
            // the helper on the next lease instead of trusting stale readiness.
            host.guest_unready(tenant);
            host.suspend_failed(tenant, unix_ms());
            tracing::warn!(tenant, detail = %format!("{error:#}"), "tenant_suspend_failed");
        }
        drop(host);
        if result.is_ok() && !still_idle {
            tracing::info!(tenant, "suspended_with_new_activity");
        }
        result
    }
    fn close_connection(&self, id: u64, tenant: &str, _purpose: Purpose) -> Result<()> {
        if self.local_runner() {
            self.host.lock().expect("host lock").close(id)?;
            return Ok(());
        }
        #[cfg(unix)]
        if self.per_job() {
            {
                let mut host = self.host.lock().expect("host lock");
                // Replacing an Attach has already removed its record. Its
                // cleanup must not stop a job still waiting for Run delivery.
                if _purpose == Purpose::Attach && !host.connection_live(id) {
                    return Ok(());
                }
                host.close(id)?;
            }
            let before_delivery = self
                .host
                .lock()
                .expect("host lock")
                .snapshot
                .leases
                .get(tenant)
                .is_some_and(|lease| !lease.delivered);
            if before_delivery {
                self.stop_job(tenant, true, false)?;
            }
            return Ok(());
        }
        let update = {
            let mut host = self.host.lock().expect("host lock");
            host.close(id)?;
            host.quota_update(tenant, unix_ms())?
        };
        if let Some(update) = update {
            self.apply_quota(update)?;
        }
        Ok(())
    }
    #[cfg(unix)]
    pub fn host_admin(&self, request: &Value) -> Result<Value> {
        let op = request["op"].as_str().context("admin operation")?;
        if op == "set_remote_cache_write_block" {
            return self.set_remote_cache_write_block(request);
        }
        if op == "publish_job_images" {
            // A per-job image rollout: new jobs boot the new generation while
            // running ones keep theirs, so no drain or restart is needed. The
            // image manager takes the host lock itself; do not hold it here.
            let generation = request["generation"]
                .as_str()
                .filter(|_| request.as_object().is_some_and(|o| o.len() == 2))
                .context("publish_job_images takes exactly a generation")?;
            self.publish_job_images(generation, unix_ms())?;
            tracing::info!(generation, "job_image_generation_published");
            return Ok(json!({"ok":true,"published":generation}));
        }
        if matches!(op, "storage_reserve" | "storage_release") {
            return self.operator_storage_admin(op, request);
        }
        ensure!(
            matches!(
                op,
                "drain_host"
                    | "undrain_host"
                    | "host_status"
                    | "clear_dax_failure"
                    | "begin_bounded_drain"
                    | "cancel_bounded_drain"
            ) && request == &json!({"op": op}),
            "invalid host admin operation"
        );
        let mut host = self.host.lock().expect("host lock");
        let mut no_op = None;
        let mut bounded_drain_started = false;
        let mut bounded_drain_cancelled = false;
        let set_at_ms = match op {
            "begin_bounded_drain" => {
                bounded_drain_started = host.begin_bounded_drain(unix_ms())?;
                if !bounded_drain_started {
                    no_op = Some(if host.snapshot.draining {
                        "already_draining"
                    } else {
                        "already_bounded"
                    });
                }
                bounded_drain_started.then(unix_ms)
            }
            "cancel_bounded_drain" => {
                bounded_drain_cancelled = host.cancel_bounded_drain()?;
                if !bounded_drain_cancelled {
                    no_op = Some(if host.snapshot.draining {
                        "fully_drained; use undrain-host"
                    } else {
                        "not_bounded"
                    });
                }
                bounded_drain_cancelled.then(unix_ms)
            }
            "clear_dax_failure" => {
                host.set_dax_failed(false)?;
                tracing::info!("host_dax_failure_cleared");
                Some(unix_ms())
            }
            "drain_host" | "undrain_host" => {
                host.set_draining(op == "drain_host")?;
                Some(unix_ms())
            }
            _ => None,
        };
        let mut reply = json!({"ok":true,"draining":host.snapshot.draining,"active_leases":active_leases(&host),
            "broker_draining":host.broker_draining,
            "broker_heartbeat_at_ms":host.broker_heartbeat_at_ms,"set_at_ms":set_at_ms,
            "accept_until_ms":host.snapshot.accept_until_ms,"no_op":no_op,
            "bounded_drain_started":bounded_drain_started,
            "bounded_drain_cancelled":bounded_drain_cancelled});
        if op == "host_status" && host.settings.mode() == crate::config::HostMode::PerJob {
            reply["storage_reservations"] = json!(host.operator_storage_reservations(unix_ms()));
            reply["active_recoveries"] = json!(host
                .snapshot
                .per_job
                .disks
                .values()
                .filter(|disk| disk.recovery.is_some())
                .count());
            reply["active_job_vms"] = json!(host
                .snapshot
                .per_job
                .executions
                .values()
                .filter(|execution| !execution.ended)
                .count());
        }
        Ok(reply)
    }

    #[cfg(unix)]
    fn operator_storage_admin(&self, op: &str, request: &Value) -> Result<Value> {
        use crate::state::jobs::storage::StorageCheck;

        let owner = request["owner"]
            .as_str()
            .filter(|owner| {
                (1..=64).contains(&owner.len())
                    && owner
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
            .context("invalid storage reservation owner")?;
        if op == "storage_release" {
            ensure!(
                request == &json!({"op":op,"owner":owner}),
                "invalid storage release request"
            );
            self.host
                .lock()
                .expect("host lock")
                .release_operator_storage(owner, unix_ms());
            return Ok(json!({"ok":true}));
        }
        let bytes = request["bytes"]
            .as_u64()
            .context("invalid storage reservation bytes")?;
        let ttl_s = request["ttl_s"]
            .as_u64()
            .filter(|ttl| (1..=21600).contains(ttl))
            .context("invalid storage reservation TTL")?;
        ensure!(
            request == &json!({"op":op,"owner":owner,"bytes":bytes,"ttl_s":ttl_s}),
            "invalid storage reserve request"
        );
        let check = self
            .host
            .lock()
            .expect("host lock")
            .reserve_operator_storage(owner, bytes, ttl_s, unix_ms)?;
        Ok(match check {
            StorageCheck::Available {
                free_bytes,
                threshold_bytes,
                reserved_bytes,
            } => {
                json!({"ok":true,"free_bytes":free_bytes,"threshold_bytes":threshold_bytes,"reserved_bytes":reserved_bytes})
            }
            StorageCheck::Short(short_bytes) => {
                json!({"ok":false,"error":"storage_reserve_short","short_bytes":short_bytes})
            }
        })
    }

    pub fn admin(&self, tenant: &str, request: &Value) -> Result<Value> {
        #[cfg(unix)]
        if self.per_job() {
            return self.job_admin(tenant, request);
        }
        let local = self.local_runner();
        ensure!(
            if local {
                tenant == crate::local_runner::RUNNER_KEY
            } else {
                self.host
                    .lock()
                    .expect("host lock")
                    .tenants
                    .values()
                    .any(|t| t.tenant == tenant)
            },
            "unknown tenant"
        );
        if !local
            && matches!(
                request["op"].as_str(),
                Some(
                    "remote_cache_probe"
                        | "remote_cache_create_only_probe"
                        | "set_remote_cache"
                        | "activate_runner_args"
                )
            )
        {
            let operations = self.tenant_operations(tenant)?;
            let _operation = operations.lock().expect("tenant operations lock");
            if request["op"] == "remote_cache_create_only_probe"
                && self.remote_cache_write_blocked()
            {
                return Ok(serde_json::to_value(
                    motor_protocol::CreateOnlyProbeReport::refused(
                        motor_protocol::CreateOnlyProbeDetail::RemoteCacheWriteBlocked,
                    ),
                )?);
            }
            // The store probe has its own object namespace and does not replace
            // the gateway's store configuration or keys, so serving jobs need
            // not stop. The tenant operations lock still excludes provisioning
            // while the probe runs.
            if request["op"] != "remote_cache_create_only_probe" {
                let host = self.host.lock().expect("host lock");
                if !host.snapshot.draining || active_leases(&host) != 0 {
                    return Ok(json!({"ok":false,"error":"remote_cache_host_not_idle"}));
                }
            }
            return self.remote_cache_admin(tenant, request);
        }
        ensure!(
            matches!(
                request["op"].as_str(),
                Some("drain" | "resume" | "cancel" | "status" | "diagnostics")
            ),
            "invalid admin operation"
        );
        // Decode the closed guest schema so the local socket cannot become an
        // alternate route to disk attachment or clock/identity mutation.
        let request: motor_protocol::TenantAgentRequest = serde_json::from_value(request.clone())?;
        if local {
            return self.control.admin(tenant, &serde_json::to_value(request)?);
        }
        if matches!(request, motor_protocol::TenantAgentRequest::Status) {
            let host = self.host.lock().expect("host lock");
            if let Some(failure) = host
                .recovery_failure(tenant)
                .filter(|failure| failure.stuck)
            {
                return Ok(json!({"ok":false,"error":"tenant_recovery_stuck",
                    "health":{"tenant_recovery_stuck":failure}}));
            }
        }
        let operations = self.tenant_operations(tenant)?;
        let _operation = operations.lock().expect("tenant operations lock");
        self.control.admin(tenant, &serde_json::to_value(request)?)
    }

    fn remote_cache_admin(&self, tenant: &str, request: &Value) -> Result<Value> {
        let op = request["op"].as_str().unwrap_or("");
        if op == "remote_cache_create_only_probe" {
            // The gateway names its cache by the tenant's account subject (its
            // key's store prefix), not by the VM's tenant name, and refuses any
            // other account itself; this check only keeps an operator typo from
            // reaching the guest.
            let subject = self
                .host
                .lock()
                .expect("host lock")
                .tenants
                .values()
                .find(|t| t.tenant == tenant)
                .map(|t| t.sub.clone());
            if subject.is_none_or(|sub| request != &json!({"op":op,"account":sub})) {
                return Ok(
                    json!({"ok":false,"exit_code":1,"cases":[],"error":"remote_cache_invalid_request"}),
                );
            }
            if self.remote_cache_write_blocked() {
                return Ok(serde_json::to_value(
                    motor_protocol::CreateOnlyProbeReport::refused(
                        motor_protocol::CreateOnlyProbeDetail::RemoteCacheWriteBlocked,
                    ),
                )?);
            }
            // The probe runs on a serving host, so wake only a tenant that is
            // not ready. A forced re-initialization would cap a busy VM at the
            // idle one-vCPU quota (see `reinitialize_locked`).
            if self.ensure_locked(tenant, unix_ms()).is_err() {
                return Ok(
                    json!({"ok":false,"exit_code":1,"cases":[],"error":"remote_cache_agent_unavailable"}),
                );
            }
            // Decode a closed diagnostic vocabulary instead of echoing an old
            // or faulty agent's arbitrary error text to the operator.
            let report = self
                .control
                .admin(tenant, request)
                .ok()
                .and_then(|value| {
                    serde_json::from_value::<motor_protocol::CreateOnlyProbeReport>(value).ok()
                })
                .filter(motor_protocol::CreateOnlyProbeReport::valid);
            return Ok(match report {
                Some(report) => serde_json::to_value(report)?,
                None => {
                    json!({"ok":false,"exit_code":1,"cases":[],"error":"remote_cache_create_only_probe_failed"})
                }
            });
        }
        let _credentials = if op == "set_remote_cache" {
            // Never format serde errors: unknown fields and invalid values can
            // contain credentials, even when decoding fails.
            let credentials = motor_protocol::RemoteCacheRequest::parse(request);
            if !credentials.as_ref().is_some_and(|request| request.valid()) {
                return Ok(json!({"ok":false,"error":"remote_cache_invalid_request"}));
            }
            credentials
        } else if request != &json!({"op":op}) {
            return Ok(json!({"ok":false,"error":"remote_cache_invalid_request"}));
        } else {
            None
        };
        // Wake errors come from the helper and the guest agent, never from the
        // request, so they are safe to log. The admin reply keeps a fixed name;
        // the operator reads the cause from this host's journal.
        if op == "activate_runner_args" {
            return Ok(match self.reinitialize_locked(tenant) {
                Ok(_) => json!({"ok":true}),
                Err(error) => {
                    tracing::error!(tenant, detail = %format!("{error:#}"), "remote_cache_activation_failed");
                    json!({"ok":false,"error":"remote_cache_activation_failed"})
                }
            });
        }
        if op == "remote_cache_probe" {
            if let Err(error) = self.reinitialize_locked(tenant) {
                tracing::error!(tenant, detail = %format!("{error:#}"), "remote_cache_agent_unavailable");
                return Ok(json!({"ok":false,"error":"remote_cache_agent_unavailable"}));
            }
        }
        let reply = self.control.admin(tenant, request);
        // Even an old or failing agent must not echo request material to the
        // operator. Only fixed error names cross the admin boundary.
        Ok(match reply {
            Ok(reply)
                if op == "remote_cache_probe"
                    && reply["ok"] == true
                    && reply["remote_cache_provisioning"] == 1 =>
            {
                json!({"ok":true,"remote_cache_provisioning":1})
            }
            _ if op == "remote_cache_probe" => {
                json!({"ok":false,"error":"remote_cache_unsupported"})
            }
            Ok(reply) if reply["ok"] == true => json!({"ok":true}),
            Ok(reply)
                if matches!(
                    reply["error"].as_str(),
                    Some(
                        "remote_cache_installed_cleanup_failed"
                            | "remote_cache_debris_cleanup_failed"
                            | "remote_cache_debris_refused"
                    )
                ) =>
            {
                let directory = reply["directory"]
                    .as_str()
                    .filter(|name| {
                        name.strip_prefix(".cache-provisioning-")
                            .is_some_and(|suffix| motor_protocol::Uuid::parse_str(suffix).is_ok())
                    })
                    .unwrap_or("unrecognized .cache-provisioning-* entry");
                json!({"ok":false,"error":reply["error"].as_str().unwrap(),"directory":directory,
                    "installed":reply["error"] == "remote_cache_installed_cleanup_failed",
                    "runner_healthy":reply["runner_healthy"].as_bool().unwrap_or(false),
                    "runner_drained":reply["runner_drained"].as_bool().unwrap_or(true)})
            }
            Ok(reply) if reply["error"] == "remote_cache_busy" => {
                let cause = reply["cause"]
                    .as_str()
                    .filter(|cause| {
                        matches!(
                            *cause,
                            "queued"
                                | "running"
                                | "fill"
                                | "starting"
                                | "reserved"
                                | "preparing"
                                | "admitting"
                                | "admission_save"
                                | "base_finish"
                                | "base_settle"
                                | "finalizing"
                                | "writer"
                        )
                    })
                    .unwrap_or("status_unavailable");
                json!({"ok":false,"error":"remote_cache_busy","cause":cause,"count":reply["count"].as_u64().unwrap_or(0)})
            }
            Ok(reply) if reply["error"] == "remote_cache_apply_failed" => {
                json!({"ok":false,"error":"remote_cache_apply_failed","runner_drained":reply["runner_drained"].as_bool().unwrap_or(true)})
            }
            _ => json!({"ok":false,"error":"remote_cache_busy_or_failed","runner_drained":true}),
        })
    }
    fn deliver(
        self: &Arc<Self>,
        claims: &Claims,
        id: u64,
        alive: &AtomicBool,
    ) -> Result<RelayStream> {
        let local = self.local_runner();
        let tenant = self
            .host
            .lock()
            .expect("host lock")
            .relay_tenant(claims)?
            .to_owned();
        let operations = (!local)
            .then(|| self.tenant_operations(&tenant))
            .transpose()?;
        let _operation = if let Some(operations) = operations.as_ref() {
            Some(match operations.try_lock() {
                Ok(operation) => operation,
                Err(std::sync::TryLockError::WouldBlock) => {
                    // A lease may have been admitted just before another lease
                    // began waking the tenant. Refuse rather than queue it behind
                    // a potentially minutes-long readiness wait.
                    ensure!(
                        !self.host.lock().expect("host lock").is_waking(&tenant),
                        Error::Refused(Refusal::HostFull)
                    );
                    operations.lock().expect("tenant operations lock")
                }
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    panic!("tenant operations lock poisoned")
                }
            })
        } else {
            None
        };
        if !local {
            self.ensure_locked(&tenant, unix_ms())?;
        }
        self.sync_remote_cache_write_block(&tenant, false)
            .map_err(|_| Error::Refused(Refusal::InternalFailure))?;
        if !local {
            self.start_events(tenant.clone());
        }
        let mut stream = self.control.relay(&tenant, 52).map_err(|error| {
            tracing::error!(tenant, port = 52, detail = %error, "tenant_job_relay_failed");
            Error::Refused(Refusal::InternalFailure)
        })?;
        let cache_write = {
            let mut host = self.host.lock().expect("host lock");
            ensure!(host.connection_live(id), "connection superseded");
            ensure!(
                alive.load(Ordering::Acquire),
                "client closed before delivery"
            );
            host.delivered(id)?;
            host.snapshot.leases[&claims.jti].cache_write
        };
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        let mut lease = relay_lease(claims, local);
        if cache_write {
            lease["cache_write"] = json!(true);
        }
        write_json(&mut stream, &lease)?;
        Ok(stream)
    }
}

#[cfg(unix)]
mod job;
#[cfg(unix)]
mod overdue_setup;
#[cfg(unix)]
mod rollback;
mod write_block;
#[cfg(unix)]
pub(crate) use job::host_available_mib;
#[cfg(target_os = "linux")]
pub(crate) use job::job_vm_memory;

fn verified_lease(claims: &Claims, burst_enabled: bool) -> Value {
    let mut lease = json!({"type":"verified_lease", "jti":claims.jti, "purpose":claims.purpose, "sub":claims.sub, "vcpus":claims.vcpus, "mem_mib":claims.mem_mib, "platform":claims.platform, "net":claims.net, "max_s":claims.max_s, "exp":claims.exp});
    if let Some(burst) = claims.mem_burst_mib.filter(|_| burst_enabled) {
        lease["mem_burst_mib"] = json!(burst);
    }
    lease
}

fn relay_lease(claims: &Claims, local: bool) -> Value {
    let mut lease = verified_lease(claims, false);
    if local {
        if let Some(hash) = &claims.workspace_key_hash {
            lease["workspace_key_hash"] = json!(hash);
        }
    }
    lease
}

struct ConnectionGuard {
    runtime: Arc<Runtime>,
    id: u64,
    alive: Arc<AtomicBool>,
    tenant: String,
    jti: String,
    purpose: Purpose,
    armed: bool,
}

enum ConnectionCleanup {
    Normal,
    #[cfg(unix)]
    ReplayWriteTimedOut,
}

impl ConnectionGuard {
    #[cfg(unix)]
    async fn finish_per_job(self, outcome: Result<job::ConnectionEnd>) -> Result<()> {
        // A Run write timeout is an ordinary disconnect: cleanup settles an
        // undelivered Run as never started and leaves a delivered job running.
        let cleanup = if self.purpose == Purpose::Attach
            && matches!(outcome, Ok(job::ConnectionEnd::ReplayWriteTimedOut))
        {
            ConnectionCleanup::ReplayWriteTimedOut
        } else {
            ConnectionCleanup::Normal
        };
        self.finish(cleanup).await;
        outcome.map(|_| ())
    }

    fn cleanup(&self, _cause: ConnectionCleanup) -> impl FnOnce() + Send + 'static {
        let runtime = self.runtime.clone();
        let id = self.id;
        let tenant = self.tenant.clone();
        let jti = self.jti.clone();
        let purpose = self.purpose;
        move || {
            #[cfg(unix)]
            if matches!(_cause, ConnectionCleanup::ReplayWriteTimedOut) {
                runtime
                    .host
                    .lock()
                    .expect("host lock")
                    .detach_job_connection(id);
                return;
            }
            if let Err(error) = runtime.close_connection(id, &tenant, purpose) {
                tracing::error!(%jti, %tenant, %error, "connection_cleanup_failed");
            }
        }
    }
    async fn finish(mut self, cause: ConnectionCleanup) {
        self.alive.store(false, Ordering::Release);
        self.armed = false;
        if tokio::task::spawn_blocking(self.cleanup(cause))
            .await
            .is_err()
        {
            tracing::error!(jti = %self.jti, "connection_cleanup_failed");
        }
    }
}
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if self.armed {
            let cleanup = self.cleanup(ConnectionCleanup::Normal);
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(cleanup);
            } else {
                std::thread::spawn(cleanup);
            }
        }
    }
}
struct PreludeGuard {
    runtime: Arc<Runtime>,
    tenant: String,
}
impl Drop for PreludeGuard {
    fn drop(&mut self) {
        self.runtime
            .host
            .lock()
            .expect("host lock")
            .prelude(&self.tenant, false);
    }
}

pub async fn serve<S>(runtime: Arc<Runtime>, mut client: S) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_with_slot(runtime, &mut client, None).await
}

pub async fn serve_with_slot<S>(
    runtime: Arc<Runtime>,
    mut client: S,
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let first = tokio::time::timeout(Duration::from_secs(10), read_frame(&mut client))
        .await
        .at(Side::Client, "lease_hello")?
        .at(Side::Client, "lease_hello")?;
    let Prelude::LeaseHello {
        token,
        requester_jwk,
        ..
    } = serde_json::from_value(first).at(Side::Client, "lease_hello")?
    else {
        return Err(closed(Side::Client, "lease_hello", "expected lease hello"));
    };
    let auth_runtime = runtime.clone();
    let auth_requester = requester_jwk.clone();
    #[cfg(unix)]
    let raw_token = token.clone();
    let authentication = tokio::task::spawn_blocking(move || {
        let result = auth_runtime.authenticate(&token, &auth_requester, unix_ms() / 1000);
        if matches!(
            result,
            Err(AuthRefusal {
                error: Error::Refused(Refusal::Auth),
                ..
            })
        ) {
            let refetch = auth_runtime
                .keys
                .write()
                .expect("keys lock")
                .should_refetch(&token, unix_ms() / 1000);
            if refetch {
                auth_runtime.refresh_keys(60);
            }
            auth_runtime.authenticate(&token, &auth_requester, unix_ms() / 1000)
        } else {
            result
        }
    })
    .await
    .at(Side::Host, "authenticate")?;
    let claims = match authentication {
        Ok(c) => c,
        Err(AuthRefusal {
            error: Error::Refused(r),
            check,
            jti,
        }) => {
            log_refusal("lease_hello", r, check, jti.as_deref());
            write_frame(
                &mut client,
                &json!({"type":"lease_refused", "reason":r.wire()}),
            )
            .await
            .at(Side::Client, "lease_refused")?;
            return Ok(());
        }
        Err(AuthRefusal { error, .. }) => return Err(error).at(Side::Host, "authenticate"),
    };
    let tenant = if runtime.per_job() {
        claims.jti.clone()
    } else {
        runtime
            .host
            .lock()
            .expect("host lock")
            .relay_tenant(&claims)
            .at(Side::Host, "binding")?
            .to_owned()
    };
    runtime
        .host
        .lock()
        .expect("host lock")
        .prelude(&tenant, true);
    let prelude_guard = PreludeGuard {
        runtime: runtime.clone(),
        tenant,
    };
    let nonce: String = rand::random::<[u8; 32]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let challenge = Challenge {
        nonce,
        host_id: claims.aud.clone(),
        ts: unix_ms() / 1000,
    };
    write_frame(&mut client, &json!({"type":"challenge", "nonce":challenge.nonce, "host_id":challenge.host_id, "ts":challenge.ts}))
        .await
        .at(Side::Client, "challenge")?;
    let response = tokio::time::timeout(Duration::from_secs(10), read_frame(&mut client))
        .await
        .at(Side::Client, "challenge_response")?
        .at(Side::Client, "challenge_response")?;
    let Prelude::ChallengeResponse { sig } =
        serde_json::from_value(response).at(Side::Client, "challenge_response")?
    else {
        return Err(closed(
            Side::Client,
            "challenge_response",
            "expected challenge response",
        ));
    };
    // Every admission re-measures host storage first, so a lease is never
    // admitted on a stale reading of the storage refusal latch.
    let storage_runtime = runtime.clone();
    tokio::task::spawn_blocking(move || storage_runtime.probe_storage())
        .await
        .at(Side::Host, "storage_probe")?;
    let verified = async {
        let mut nonces = Nonces::default();
        nonces
            .verify(&challenge, &claims, &requester_jwk, &sig, unix_ms() / 1000)
            .map_err(|_| (Error::Refused(Refusal::Auth), "challenge_signature"))?;
        let local_status = if claims.purpose == Purpose::Run && runtime.local_runner() {
            // A hold can take effect after the last broker heartbeat. Check
            // before accepting the lease so the caller can retry without Run
            // or bundle delivery. The runner still decides final admission.
            let runner = runtime.clone();
            let max_s = claims.max_s;
            let status = tokio::task::spawn_blocking(move || {
                runner
                    .read_local_runner_status()
                    .ok()
                    .filter(|status| status.hold_allows_run(unix_ms(), max_s))
            })
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "local_runner_status_unavailable");
                None
            });
            Some(status.ok_or((Error::Refused(Refusal::Capacity), "runner_capacity"))?)
        } else {
            None
        };
        let (id, _execution, first_claim) = {
            let mut host = runtime.host.lock().expect("host lock");
            // Count and claim under one lock so concurrent requests cannot
            // both take the same slot. A re-claim already owns its own slot.
            if local_status.as_ref().is_some_and(|status| {
                status.remaining_slots(host.live_run_leases(Some(&claims.jti))) == 0
            }) {
                return Err((Error::Refused(Refusal::Capacity), "runner_capacity"));
            }
            host.consume_nonce(challenge.nonce, challenge.ts, unix_ms() / 1000)
                .map_err(|error| (error, "challenge_nonce"))?;
            let first_claim = !host.snapshot.per_job.executions.contains_key(&claims.jti)
                && claims.cache_write == Some(true)
                && !host.snapshot.remote_cache_write_blocked;
            let (id, _) = host
                .claim(claims.clone(), unix_ms())
                .map_err(|error| (error, "admission"))?;
            if claims.purpose == Purpose::Attach
                && matches!(host.settings, crate::config::HostSettings::PerJob(_))
            {
                // Subscribe under the admission lock so even an immediately
                // superseded Attach sees its closure instead of an Auth refusal.
                let updates = host
                    .watch_connection(id)
                    .map_err(|error| (error, "admission"))?;
                return Ok((id, updates, false));
            }
            let execution = (matches!(host.settings, crate::config::HostSettings::PerJob(_))
                && claims.purpose == Purpose::Run)
                .then(|| host.snapshot.per_job.executions[&claims.jti].clone());
            (id, execution, first_claim)
        };
        // The image manager takes the host lock itself to read the job's
        // generation, and std's Mutex is not reentrant: acquiring with the guard
        // above still held hangs the first per-job admission and, with it, every
        // later heartbeat and admin request.
        let helper_admission = _execution.is_some() && first_claim;
        #[cfg(unix)]
        if let Some(execution) = _execution {
            if let Err(error) = runtime.job_resources.acquire(&execution) {
                tracing::error!(jti = claims.jti, %error, "job_resources_refused");
                let mut host = runtime.host.lock().expect("host lock");
                host.job_boot_failed(&claims.jti, unix_ms())
                    .map_err(|error| (error, "admission"))?;
                host.job_stopped_at(&claims.jti, false, unix_ms())
                    .map_err(|error| (error, "admission"))?;
                host.close(id).map_err(|error| (error, "admission"))?;
                return Err((Error::Refused(Refusal::HostFull), "job_resources"));
            }
        }
        let host = runtime.host.lock().expect("host lock");
        Ok((
            id,
            host.watch_connection(id)
                .map_err(|error| (error, "admission"))?,
            helper_admission,
        ))
    }
    .await;
    let (id, mut updates, _helper_admission) = match verified {
        Ok(value) => value,
        Err((Error::Refused(r), check)) => {
            log_refusal("challenge", r, check, Some(&claims.jti));
            write_frame(
                &mut client,
                &json!({"type":"lease_refused", "reason":r.wire()}),
            )
            .await
            .at(Side::Client, "lease_refused")?;
            return Ok(());
        }
        Err((e, _)) => {
            // A journal failure (a full disk, most often) is still answered,
            // so the requester logs why instead of seeing a closed connection.
            let reason = e.refusal();
            log_refusal("challenge", reason, "admission", Some(&claims.jti));
            write_frame(
                &mut client,
                &json!({"type":"lease_refused", "reason":reason.wire()}),
            )
            .await
            .at(Side::Client, "lease_refused")?;
            return Err(e).at(Side::Host, "admission");
        }
    };
    // Only a verified challenge releases the pre-authentication connection budget.
    drop(slot);
    tracing::info!(jti = %claims.jti, "lease_connected");
    let alive = Arc::new(AtomicBool::new(true));
    let connection = ConnectionGuard {
        runtime: runtime.clone(),
        id,
        alive: alive.clone(),
        tenant: prelude_guard.tenant.clone(),
        jti: claims.jti.clone(),
        purpose: claims.purpose,
        armed: true,
    };
    drop(prelude_guard);
    #[cfg(unix)]
    if runtime.per_job() {
        if _helper_admission {
            let r = runtime.clone();
            let c = claims.clone();
            tokio::task::spawn_blocking(move || r.admit_job_cache_write(true, &c, &raw_token))
                .await
                .at(Side::Host, "helper_cache_write_admission")?;
        }
        let exchange = async {
            let outcome = job::serve(runtime.clone(), &claims, id, &mut client).await;
            if matches!(outcome, Ok(job::ConnectionEnd::SentFinalFrames)) {
                // A late heartbeat left unread when the socket is dropped can
                // reset the connection and lose the final settlement frame.
                close_client(&mut client, &claims.jti).await;
            }
            outcome
        };
        let displaced = async {
            if claims.purpose == Purpose::Attach {
                connection_ended(&mut updates, None).await;
                return;
            }
            let closed = updates
                .wait_for(|state| *state == ConnectionState::Closed)
                .await
                .is_ok();
            if !closed {
                // A Run relay only reacts to explicit closure, not to expiry
                // removing the watch sender while the job can still settle.
                std::future::pending::<()>().await;
            }
        };
        let outcome = tokio::select! {
            biased;
            _ = displaced => return Ok(()),
            outcome = exchange => outcome,
        };
        return connection.finish_per_job(outcome).await;
    }
    // Set once the connection enters the relay or a stored replay; from then
    // on it ends with a graceful drain.
    let streamed = AtomicBool::new(false);
    // Set once this connection has written the job's final frames to the
    // client. Delivery is only recorded after the client then closes cleanly.
    let terminal_written = AtomicBool::new(false);
    let outcome = async {
    let deadline = tokio::time::Instant::now()
        + Duration::from_millis(claims.exp.saturating_mul(1000).saturating_sub(unix_ms()));
    match await_admission(&mut updates, deadline).await {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(reason) => {
            log_refusal("admission_wait", reason, "admission", Some(&claims.jti));
            write_frame(
                &mut client,
                &json!({"type":"lease_refused", "reason":reason.wire()}),
            )
            .await
            .at(Side::Client, "lease_refused")?;
            return Ok(());
        }
    }
    let connected = async {
        write_frame(&mut client, &json!({"type":"lease_ok"})).await.at(Side::Client, "lease_ok")?;
        // Wait for a client frame before waking the guest. A client that disappears
        // immediately after lease_ok has never delivered a lease to the runner.
        let remaining = claims.exp.saturating_mul(1000).saturating_sub(unix_ms());
        let first = tokio::time::timeout(Duration::from_millis(remaining), read_frame(&mut client))
            .await
            .at(Side::Client, "first_frame")?
            .at(Side::Client, "first_frame")?;
        let stored = relay_state(&runtime, &claims.jti, |host, jti| host.host_settled_frames(jti, 0).is_some()).await?;
        if stored {
            streamed.store(true, Ordering::Release);
            return serve_stored(&runtime, &claims.jti, &first, &mut client, &terminal_written).await;
        }
        let delivery_runtime = runtime.clone();
        let delivery_claims = claims.clone();
        let mut delivery = tokio::task::spawn_blocking(move || {
            delivery_runtime.deliver(&delivery_claims, id, &alive)
        });
        let mut buffered = Vec::new();
        let mut buffer = [0; 8192];
        let stream = loop {
            tokio::select! {
                biased;
                n = client.read(&mut buffer), if buffered.len() < FRAME_LIMIT => {
                    let n = n.at(Side::Client, "delivery")?;
                    if n == 0 {
                        return Err(closed(Side::Client, "delivery", "client closed before delivery"));
                    }
                    buffered.extend_from_slice(&buffer[..n]);
                }
                stream = &mut delivery => {
                    match stream.at(Side::Host, "delivery")? {
                        Ok(stream) => break stream,
                        Err(error) => {
                            let reason = error.downcast_ref::<Error>().and_then(|error| match error {
                                Error::Refused(reason) => Some(*reason),
                                _ => None,
                            }).unwrap_or(Refusal::InternalFailure);
                            tracing::error!(jti = claims.jti, detail = %error, reason = reason.wire(), "tenant_delivery_failed");
                            write_frame(&mut client,&json!({"type":"lease_refused","reason":reason.wire()})).await.at(Side::Client, "lease_refused")?;
                            return Err(error).at(Side::Host, "delivery");
                        }
                    }
                }
            }
        };
        let mut guest = stream.into_async().at(Side::Host, "relay_start")?;
        write_frame(&mut guest, &first).await.at(Side::Guest, "relay_start")?;
        guest.write_all(&buffered).await.at(Side::Guest, "relay_start")?;
        streamed.store(true, Ordering::Release);
        // Split a borrow, not the stream itself: once the relay ends, `serve`
        // still needs the client stream to close it gracefully.
        let (mut cr, cw) = tokio::io::split(&mut client);
        let cw = tokio::sync::Mutex::new(cw);
        #[cfg(unix)]
        let (gr, mut gw) = guest.split();
        #[cfg(windows)]
        let (gr, mut gw) = tokio::io::split(&mut guest);
        // Buffered, so the output pump can tell which frames have already
        // arrived in full and take them as one batch.
        let mut gr = tokio::io::BufReader::with_capacity(RELAY_READ_BUFFER, gr);
        // This connection owns the reverse drain after decoding Terminal or
        // selecting host-settled final frames; ownership is not client delivery.
        let draining_terminal = AtomicBool::new(false);
        let relay_trace = crate::relay::RelayTrace::new(&claims.jti);
        // Set once writing to the guest has failed because the guest closed
        // its end. Client input is then read and discarded, and the guest's
        // output keeps flowing to the client until the guest's stream ends.
        let guest_input_closed = AtomicBool::new(false);
        // Copy by hand rather than with tokio::io::copy, so a failure says
        // whether reading the client or writing the guest failed.
        let to_guest = async {
            let mut buffer = vec![0; 16384];
            loop {
                // Bound each input turn, including the discard-only terminal drain.
                tokio::task::yield_now().await;
                let n = cr.read(&mut buffer).await.at(Side::Client, "relay")?;
                if n == 0 {
                    tracing::info!(jti = claims.jti, side = "client", step = "relay", cause = "eof", "connection_closed");
                    return Ok::<(), anyhow::Error>(());
                }
                if draining_terminal.load(Ordering::Acquire) || guest_input_closed.load(Ordering::Acquire) {
                    continue;
                }
                if let Err(error) = relay_trace.guest_input(&mut gw, &buffer[..n]).await {
                    if draining_terminal.load(Ordering::Acquire)
                        && matches!(error.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::NotConnected)
                    {
                        tracing::debug!(jti = claims.jti, side = "guest", step = "relay", cause = %error, "guest_input_closed_during_terminal_drain");
                        continue;
                    }
                    if matches!(error.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::NotConnected) {
                        // The tenant runner closes a job stream as soon as it
                        // has written the terminal, without reading what the
                        // client sent since (its one-per-second heartbeats).
                        // Frames it wrote before closing are still queued for
                        // this relay, so a failed write here must not end the
                        // relay: the guest's output side decides when it ends.
                        tracing::warn!(jti = claims.jti, operation = "write_guest_uds", cause = %error, "guest_input_closed");
                        relay_trace.guest_input_closed();
                        guest_input_closed.store(true, Ordering::Release);
                        continue;
                    }
                    tracing::warn!(jti = claims.jti, operation = "write_guest_uds", cause = %error, "relay_io_failed");
                    return Err(error).at(Side::Guest, "relay");
                }
            }
        };
        // Bound read-ahead for real output without coupling transport-only
        // heartbeats to the Host-state work in the ordered output pump.
        let (guest_frames, mut frames) = tokio::sync::mpsc::channel(1);
        let read_guest = async {
            loop {
                tokio::task::yield_now().await;
                let mut batch = Vec::new();
                let mut read_error = None;
                let mut ended = false;
                for _ in 0..RELAY_BATCH_FRAMES {
                    match read_frame(&mut gr).await {
                        Ok(frame) if frame["type"] == "heartbeat" && frame.get("seq").is_none() => {
                            // Transport keepalives have no durable sequence. They
                            // must remain writable while output or settlement
                            // waits for the Host mutex or a journal sync.
                            relay_trace.client_frame(&mut *cw.lock().await, &frame).await.at(Side::Client, "relay")?;
                        }
                        Ok(frame) => {
                            ended = frame["type"] == "terminal";
                            batch.push(frame);
                        }
                        Err(error) => {
                            read_error = Some(error);
                            ended = true;
                        }
                    }
                    if ended || !buffered_frame_ready(gr.buffer()) {
                        break;
                    }
                }
                if (!batch.is_empty() || read_error.is_some())
                    && guest_frames.send((batch, read_error)).await.is_err()
                {
                    break;
                }
                if ended {
                    break;
                }
            }
            Ok::<(), anyhow::Error>(())
        };
        let to_client = async {
            let mut cursor: u64 = 0;
            loop {
                // Ready sockets and fast state replies must not monopolise the
                // shared task. Each turn handles at most one batch of guest
                // frames before yielding; slow state work also yields while awaited.
                tokio::task::yield_now().await;
                let first = {
                    let read = frames.recv();
                    tokio::pin!(read);
                    loop {
                        tokio::select! {
                            result = &mut read => { break Some(result); },
                            // Each check takes the Host mutex, and every open relay
                            // runs one, so a short period here is itself a large
                            // source of mutex contention on a busy host.
                            _ = tokio::time::sleep(SETTLED_POLL) => {
                                let frames = relay_state(&runtime, &claims.jti, move |host, jti| host.host_settled_frames(jti, cursor.saturating_add(1))).await?;
                                if let Some(frames) = frames {
                                    draining_terminal.store(true, Ordering::Release);
                                    for frame in frames { relay_trace.client_frame(&mut *cw.lock().await, &frame).await.at(Side::Client, "relay")?; }
                                    terminal_written.store(true, Ordering::Release);
                                    break None;
                                }
                            }
                        }
                    }
                };
                let Some(first) = first else { return Ok::<(),anyhow::Error>(()); };
                // Frames the guest has already delivered in full go out as one
                // batch behind one host-state round trip. Recording the output
                // watermark is a durable snapshot write that waits for the Host
                // mutex; paid per frame, it held a busy tenant to about one frame
                // a second, so a replay or the burst after a cancel never reached
                // its terminal before the client gave up. Only complete buffered
                // frames join, so the batch never waits on the guest.
                let Some((batch, read_error)) = first else { return Ok(()); };
                let settled = relay_state(&runtime, &claims.jti, move |host, jti| host.host_settled_frames(jti, cursor.saturating_add(1))).await?;
                if let Some(frames) = settled {
                    draining_terminal.store(true, Ordering::Release);
                    if let Some(terminal) = batch.iter().find(|frame| frame["type"] == "terminal").cloned() {
                        relay_state(&runtime, &claims.jti, move |host, jti| host.receive_terminal(jti, terminal, unix_ms())).await??;
                    }
                    tracing::warn!(jti=claims.jti, "host_settled_runner_frame_ignored");
                    for frame in frames { relay_trace.client_frame(&mut *cw.lock().await,&frame).await.at(Side::Client, "relay")?; }
                    terminal_written.store(true, Ordering::Release);
                    return Ok::<(),anyhow::Error>(());
                }
                // The batch's highest sequence is durable before any of its
                // frames is visible, so the watermark stays at or above all
                // output the client may have seen.
                if let Some(seq) = batch.iter().filter_map(|frame| frame["seq"].as_u64()).max() {
                    relay_state(&runtime, &claims.jti, move |host, jti| host.watermark(jti, seq)).await?.at(Side::Host, "relay")?;
                    cursor = cursor.max(seq);
                }
                for frame in batch {
                if frame["type"] == "terminal" {
                    // The guest may close its input as soon as it emits Terminal.
                    // Client heartbeats must not cancel Terminal/hosted_terminal
                    // forwarding while this connection waits for billing.
                    draining_terminal.store(true, Ordering::Release);
                    if runtime.sandboxed() {
                        relay_trace.client_frame(&mut *cw.lock().await, &frame).await.at(Side::Client, "relay")?;
                        terminal_written.store(true, Ordering::Release);
                        return Ok::<(),anyhow::Error>(());
                    }
                    let control = runtime.control.clone();
                    let tenant = relay_state(&runtime, &claims.jti, |host, jti| host.snapshot.leases[jti].tenant.clone()).await?;
                    let sample = tokio::task::spawn_blocking(move || control.metrics(&tenant).map(|s|(tenant,s))).await.at(Side::Host, "relay")?;
                    let terminal = frame.clone();
                    relay_state(&runtime, &claims.jti, move |host, jti| {
                        if let Ok((tenant,sample)) = sample { host.sample(&tenant,sample).at(Side::Host, "relay")?; }
                        host.receive_terminal(jti, terminal, unix_ms()).at(Side::Host, "relay")
                    }).await??;
                    let hosted = loop {
                        let value = relay_state(&runtime, &claims.jti, |host, jti| host.snapshot.billing.get(jti).and_then(|b| b.hosted_terminal.clone())).await?;
                        if let Some(value) = value { break value; }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    };
                    relay_trace.client_frame(&mut *cw.lock().await, &frame).await.at(Side::Client, "relay")?;
                    relay_trace.client_frame(&mut *cw.lock().await, &hosted).await.at(Side::Client, "relay")?;
                    terminal_written.store(true, Ordering::Release);
                    tracing::debug!(jti = claims.jti, "connection_terminal_written");
                    return Ok::<(),anyhow::Error>(());
                }
                relay_trace.client_frame(&mut *cw.lock().await, &frame).await.at(Side::Client, "relay")?;
                }
                if let Some(error) = read_error {
                    return Err(error).at(Side::Guest, "relay");
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        };
        let to_client = async {
            tokio::pin!(read_guest, to_client);
            tokio::select! {
                result = &mut to_client => result,
                result = &mut read_guest => { result?; to_client.await }
            }
        };
        tokio::select! { result = to_guest => { result?; }, result = to_client => { result?; } }
        Ok(())
    };
    let result = tokio::select! { result = connected => result, _ = connection_ended(&mut updates, (claims.purpose == Purpose::Run).then_some(deadline)) => Ok(()) };
    if streamed.load(Ordering::Acquire) {
        // The connection record, and with it the lease's hold on the tenant,
        // stays in place until this drain ends; `connection.finish()` runs after.
        let clean = close_client(&mut client, &claims.jti).await;
        if clean && terminal_written.load(Ordering::Acquire) {
            relay_state(&runtime, &claims.jti, |host, jti| host.terminal_delivered(jti, unix_ms())).await?.at(Side::Host, "terminal_delivered")?;
            tracing::debug!(jti = claims.jti, "connection_terminal_delivered");
        }
    }
    result
    }.await
    .map_err(|error| error.context(ConnectionJob(claims.jti.clone())));
    connection.finish(ConnectionCleanup::Normal).await;
    outcome
}

// The output pump awaits each reply before submitting more state work: it has
// at most one outstanding request, including when the Host mutex or disk stalls.
// The mutex and durable journal writes never run on the relay's async worker.
async fn relay_state<T: Send + 'static>(
    runtime: &Arc<Runtime>,
    jti: &str,
    operation: impl FnOnce(&mut Host, &str) -> T + Send + 'static,
) -> Result<T> {
    let runtime = runtime.clone();
    let jti = jti.to_owned();
    tokio::task::spawn_blocking(move || {
        operation(&mut runtime.host.lock().expect("host lock"), &jti)
    })
    .await
    .at(Side::Host, "relay")
}

async fn serve_stored(
    runtime: &Runtime,
    job: &str,
    first: &Value,
    client: &mut (impl AsyncRead + AsyncWrite + Unpin),
    terminal_written: &AtomicBool,
) -> Result<()> {
    if first["type"] != "hello" {
        return Err(closed(Side::Client, "stored_hello", "expected hello"));
    }
    write_frame(
        client,
        &json!({"type":"hello", "protocol_version":1,"started":true}),
    )
    .await
    .at(Side::Client, "stored_hello")?;
    loop {
        let request = read_frame(client)
            .await
            .at(Side::Client, "stored_request")?;
        if request["job_id"] != job {
            return Err(closed(Side::Client, "stored_request", "operation_refused"));
        }
        match request["type"].as_str() {
            Some("attach") => {
                let from = request["from_seq"]
                    .as_u64()
                    .context("attach cursor")
                    .at(Side::Client, "stored_request")?;
                let frames = runtime
                    .host
                    .lock()
                    .expect("host lock")
                    .host_settled_frames(job, from)
                    .context("stored terminal")
                    .at(Side::Host, "stored_terminal")?;
                for frame in frames {
                    write_frame(client, &frame)
                        .await
                        .at(Side::Client, "stored_terminal")?;
                }
                terminal_written.store(true, Ordering::Release);
                return Ok(());
            }
            Some("job_status") => {
                let mut terminal = runtime.host.lock().expect("host lock").snapshot.billing[job]
                    .terminal
                    .clone()
                    .context("stored terminal")
                    .at(Side::Host, "stored_status")?;
                terminal
                    .as_object_mut()
                    .context("terminal")
                    .at(Side::Host, "stored_status")?
                    .remove("type");
                write_frame(client, &json!({"type":"job_status_reply","job_id":job,"state":"ended","terminal":terminal,"unit":null,"unit_alive":false})).await.at(Side::Client, "stored_status")?;
            }
            Some("cancel") => write_frame(client, &json!({"type":"cancel_reply","job_id":job}))
                .await
                .at(Side::Client, "stored_cancel")?,
            _ => return Err(closed(Side::Client, "stored_request", "operation_refused")),
        }
    }
}

/// How long a connection that has finished sending waits for its client to
/// read the rest and close. Everything still in flight at that point fits in
/// the two ends' socket buffers: Linux and macOS autotune each to a few MiB at
/// most, so under 16 MiB in all. Two minutes covers that at about 140 KiB/s,
/// well below the slowest rate seen from a real client (about 320 KiB/s). A
/// client that has everything closes at once; this bound only limits how long
/// a stalled one holds the connection open.
pub const CLIENT_DRAIN_DEADLINE: Duration = Duration::from_secs(120);

/// Ends a client connection that carried job frames so that frames already
/// written still reach the client.
///
/// Dropping a TCP socket while the client's heartbeats sit unread in its
/// receive queue, or arrive after the drop, makes the kernel answer with a
/// reset. A reset discards whatever the host had not yet sent, and can make the
/// client discard what it had not yet read, so a slow client lost the end of
/// its output and the terminal record. Instead, finish the write side (TLS
/// close_notify, then FIN after all queued data), then read and discard client
/// input until the client closes, bounded by [`CLIENT_DRAIN_DEADLINE`]. Returns
/// true when the client closed its side within the deadline, and false when
/// shutdown or a read failed or the deadline passed. The caller uses true as
/// its delivery signal: a client that closes with frames still unread in its
/// socket resets the connection rather than closing it, though the host cannot
/// see whether the client program itself handled them.
async fn close_client(client: &mut (impl AsyncRead + AsyncWrite + Unpin), jti: &str) -> bool {
    let started = tokio::time::Instant::now();
    let deadline = started + CLIENT_DRAIN_DEADLINE;
    let shutdown = match tokio::time::timeout_at(deadline, client.shutdown()).await {
        Ok(result) => result.map_err(|error| format!("{:?}: {error}", error.kind())),
        Err(_) => Err("timed out".to_owned()),
    };
    if let Err(cause) = shutdown {
        tracing::info!(
            jti,
            side = "client",
            step = "drain",
            cause,
            "client_drain_ended"
        );
        return false;
    }
    let mut buffer = [0; 4096];
    let cause = loop {
        match tokio::time::timeout_at(deadline, client.read(&mut buffer)).await {
            Ok(Ok(0)) => break None,
            Ok(Ok(_)) => {}
            // A TLS client that closes its socket without sending close_notify
            // shows up as UnexpectedEof; count it as a close, like a plain EOF.
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => break None,
            Ok(Err(error)) => break Some(format!("{:?}: {error}", error.kind())),
            Err(_) => break Some("timed out".to_owned()),
        }
    };
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match cause {
        None => {
            tracing::debug!(jti, elapsed_ms, "client_drain_closed");
            true
        }
        Some(cause) => {
            tracing::info!(
                jti,
                side = "client",
                step = "drain",
                cause,
                elapsed_ms,
                "client_drain_ended"
            );
            false
        }
    }
}

async fn await_admission(
    updates: &mut tokio::sync::watch::Receiver<ConnectionState>,
    deadline: tokio::time::Instant,
) -> Result<bool, Refusal> {
    loop {
        let state = *updates.borrow_and_update();
        match state {
            ConnectionState::Refused(reason) => return Err(reason),
            ConnectionState::Closed => return Ok(false),
            _ if tokio::time::Instant::now() >= deadline => return Err(Refusal::Expired),
            ConnectionState::Ready | ConnectionState::Live(_) => return Ok(true),
            ConnectionState::Waiting => {}
        }
        tokio::select! {
            biased;
            changed = updates.changed() => { if changed.is_err() { return Ok(false); } },
            _ = tokio::time::sleep_until(deadline) => return Err(Refusal::Expired),
        }
    }
}

async fn connection_ended(
    updates: &mut tokio::sync::watch::Receiver<ConnectionState>,
    deadline: Option<tokio::time::Instant>,
) {
    loop {
        let state = *updates.borrow_and_update();
        if matches!(state, ConnectionState::Closed | ConnectionState::Refused(_)) {
            return;
        }
        let before_admission = !matches!(
            state,
            ConnectionState::Live(LeaseState::Admitted | LeaseState::Started | LeaseState::Ended)
        );
        tokio::select! {
            biased;
            changed = updates.changed() => { if changed.is_err() { return; } },
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)), if before_admission && deadline.is_some() => return,
        }
    }
}

/// Most guest frames one relay batch forwards behind a single host-state round trip.
const RELAY_BATCH_FRAMES: usize = 256;
/// Read buffer for the guest side of a relay, large enough to hold a burst of frames.
const RELAY_READ_BUFFER: usize = 256 * 1024;
/// How often a relay waiting for guest output checks whether the host settled its job.
const SETTLED_POLL: Duration = Duration::from_millis(500);

/// Whether `buffer` already holds one whole length-prefixed frame, so
/// `read_frame` returns it without waiting on the socket.
fn buffered_frame_ready(buffer: &[u8]) -> bool {
    match buffer {
        [a, b, c, d, rest @ ..] => rest.len() >= u32::from_be_bytes([*a, *b, *c, *d]) as usize,
        _ => false,
    }
}

pub async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> Result<Value> {
    let n = reader.read_u32().await? as usize;
    ensure!(n > 0 && n <= FRAME_LIMIT, "invalid frame length");
    let mut bytes = zeroize::Zeroizing::new(vec![0; n]);
    reader.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}
pub async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), frame: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(frame)?;
    ensure!(bytes.len() <= FRAME_LIMIT, "frame too large");
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(unix)]
pub async fn admin_socket(runtime: Arc<Runtime>, path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        // SAFETY: geteuid has no arguments or preconditions.
        ensure!(
            metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() },
            "admin path is not an owned socket"
        );
        match std::os::unix::net::UnixStream::connect(path) {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                std::fs::remove_file(path)?
            }
            _ => bail!("admin socket already active"),
        }
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    loop {
        let (mut stream, _) = listener.accept().await?;
        let runtime = runtime.clone();
        tokio::spawn(async move {
            let result = async {
                let mut frame = motor_protocol::SecretJson::new(read_frame(&mut stream).await?);
                let result = if frame.value().get("tenant").is_some() {
                    let tenant = frame.value()["tenant"]
                        .as_str()
                        .context("tenant")?
                        .to_owned();
                    frame
                        .value_mut()
                        .as_object_mut()
                        .context("admin object")?
                        .remove("tenant");
                    tokio::task::spawn_blocking(move || runtime.admin(&tenant, frame.value()))
                        .await??
                } else {
                    tokio::task::spawn_blocking(move || runtime.host_admin(frame.value())).await??
                };
                write_frame(&mut stream, &result).await
            }
            .await;
            if result.is_err() {
                let _ =
                    write_frame(&mut stream, &json!({"ok":false,"error":"admin_refused"})).await;
            }
        });
    }
}

#[cfg(test)]
mod buffered_frame_tests {
    use super::buffered_frame_ready;

    #[test]
    fn needs_the_length_prefix_and_the_whole_body() {
        assert!(!buffered_frame_ready(&[]));
        assert!(!buffered_frame_ready(&[0, 0, 0]));
        assert!(buffered_frame_ready(&[0, 0, 0, 0]));
        assert!(!buffered_frame_ready(&[0, 0, 0, 2, b'{']));
        assert!(buffered_frame_ready(&[0, 0, 0, 2, b'{', b'}', 0]));
    }
}
