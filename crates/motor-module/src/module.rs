use crate::{
    managed_settings::Declaration,
    storage::{JobAttribution, StoreDamage},
    Config, JobStream, Motor,
};
use cortexkit_store_types::{StorageBackend, StorageDescriptor};
use motor_protocol::*;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
};
#[cfg(test)]
use subc_client_rs::HealthStatus;
use subc_client_rs::{
    async_trait,
    config::{
        ConfigDeclareRequest, ConfigError, ConfigReviewReply, ConfigReviewRequest, ConfigState,
        ConfigView,
    },
    BindDecision, CatalogUpdateError, ConnectionEnd, HandlerOutcome, HealthAnswer, HealthReport,
    ModuleHandle, ModuleHandler, RequestClass, RequestCtx, RequestPool, RequestPools,
    RouteBindRequest, RouteHandle,
};
use subc_protocol::{
    manifest::{
        Bindings, CapabilityDeclarations, Concurrency, IdentityBinding, ManagementOperation,
        ManagementOperationKind, ModuleManifest, ProviderRole, StorageBinding, StorageKind,
        StorageScope, TrustTier,
    },
    scope::FLOW_SCOPES_CAPABILITY,
    ModuleHelloAckBody, Principal,
};

#[cfg(test)]
mod managed_settings_tests;

pub const CAPABILITY: &str = "exec-remote/v1";
pub const DEFAULT_MODULE_ID: &str = "ck-motor";
// Dispatch capacity, not job admission: runners and hosted tenants decide
// whether a job fits. Attach also holds a slot until the job's terminal record.
pub const LONG_HELD_LIMIT: usize = 256;
/// How long a request that needs module storage waits for startup to open it
/// before it is refused as `motor_unavailable`.
///
/// The SDK reads no frames until `on_hello_ack` returns, so the handler opens
/// storage in the background and requests wait for it instead. The bound is
/// under the SDK consumer's default call timeout (30 s), so a caller on default
/// options receives this typed, retryable refusal rather than its own timeout.
/// It still covers the first eight attempts with the startup backoff (about 13 s
/// of sleeps), long enough for an old process shutting down to release its lease.
pub const STORAGE_READY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

/// Where startup is in opening module storage. Requests wait while it is
/// `Opening`; any other state answers them at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StorageState {
    /// No HELLO_ACK has started a storage open on this connection.
    NotStarted,
    /// The startup task is opening storage or retrying after a temporary failure.
    Opening,
    Ready,
    /// No more opens until restart. Keep the concrete cause for callers.
    Failed(StoreDamage),
}

struct StartupRetries {
    delay: std::time::Duration,
    logged: HashMap<String, tokio::time::Instant>,
}

impl StartupRetries {
    fn new() -> Self {
        Self {
            delay: std::time::Duration::from_millis(100),
            logged: HashMap::new(),
        }
    }

    fn log(&mut self, detail: &str) {
        let now = tokio::time::Instant::now();
        self.logged
            .retain(|_, at| now.duration_since(*at) < std::time::Duration::from_secs(600));
        if !self.logged.contains_key(detail) {
            log_startup_error(detail);
            self.logged.insert(detail.to_owned(), now);
        }
    }

    async fn wait(&mut self) {
        tokio::time::sleep(self.delay).await;
        self.delay = (self.delay * 2).min(std::time::Duration::from_secs(30));
    }
}

fn log_startup_error(detail: &str) {
    tracing::warn!(%detail, "ck-motor storage unavailable");
}

fn request_class(body: &[u8]) -> RequestClass {
    // Callers serialize the operation first. The direct CLI's sorted JSON puts
    // its reattach secret first instead; peek only at that small envelope head,
    // never at params or at an unbounded command/payload on the frame reader.
    let head = &body[..body.len().min(256)];
    let op = if head.starts_with(br#"{"direct_secret":""#) {
        head.windows(3)
            .position(|window| window == br#"",""#)
            .map(|offset| &head[offset + 2..])
            .unwrap_or_default()
    } else {
        head.strip_prefix(b"{").unwrap_or_default()
    };
    for (prefix, label) in [
        (br#""op":"exec.run""#.as_slice(), "exec.run"),
        (br#""method":"exec.run""#.as_slice(), "exec.run"),
        (br#""op":"exec.attach""#.as_slice(), "exec.attach"),
        (br#""method":"exec.attach""#.as_slice(), "exec.attach"),
    ] {
        if op
            .strip_prefix(prefix)
            .is_some_and(|rest| matches!(rest.first(), Some(b',' | b'}')))
        {
            return RequestClass::long_held().with_op(label);
        }
    }
    RequestClass::default_pool()
}

fn first_envelope_key(body: &[u8]) -> String {
    let head = body[..body.len().min(256)].trim_ascii_start();
    let Some(head) = head.strip_prefix(b"{") else {
        return "<unavailable>".into();
    };
    String::deserialize(&mut serde_json::Deserializer::from_slice(
        head.trim_ascii_start(),
    ))
    .map(|key| key.chars().take(64).collect())
    .unwrap_or_else(|_| "<unavailable>".into())
}

#[derive(Default)]
struct PoolFallbacks {
    total: AtomicU64,
    last_warning: Mutex<Option<std::time::Instant>>,
}

impl PoolFallbacks {
    fn record(&self, op: &'static str, body: &[u8], now: std::time::Instant) {
        let total = self.total.fetch_add(1, Ordering::Relaxed) + 1;
        let mut last = self.last_warning.lock().unwrap();
        if last.is_some_and(|last| {
            now.saturating_duration_since(last) < std::time::Duration::from_secs(60)
        }) {
            return;
        }
        *last = Some(now);
        drop(last);
        tracing::warn!(
            op,
            first_key = ?first_envelope_key(body),
            total,
            "long-held request used default pool"
        );
    }
}
mod eligibility;
use eligibility::OPERATION as ELIGIBILITY_OP;

pub const OPERATIONS: &[&str] = &[
    "exec.run",
    "exec.attach",
    "exec.cancel",
    "exec.status",
    ELIGIBILITY_OP,
];

pub(crate) const WINDOWS_CAPABILITY: &str = "exec-remote-windows/v1";
pub(crate) const MACOS_CAPABILITY: &str = "exec-remote-macos/v1";
pub(crate) const NETWORK_CAPABILITY: &str = "exec-remote-net/v1";
pub(crate) const OFFLINE_CAPABILITY: &str = "exec-remote-offline/v1";
/// Always advertised: an `exec.run` request may carry `return_paths`, and the
/// job's stream then has a `return_result` record before its terminal record.
/// Callers send non-empty `return_paths` only to a module that lists it.
pub(crate) const RETURN_CAPABILITY: &str = "exec-remote-return/v1";
/// Always advertised next to `RETURN_CAPABILITY`: an `exec.run` request may set
/// `return_chunked`, and the job's stream then has `return_chunk` records and
/// one `return_manifest` before its terminal record instead of `return_result`.
/// A runner too old to send them refuses the job with
/// `return_chunked_unsupported` before it runs.
pub(crate) const RETURN_CHUNKED_CAPABILITY: &str =
    cortexkit_exec_remote_types::RETURN_CHUNKED_CAPABILITY;

/// The name the CortexKit apps and `ck` show for this module instead of its id.
pub const DISPLAY_NAME: &str = "Remote Builds";
/// Lucide icon name the apps show beside the module.
pub const ICON: &str = "hammer";

/// The project's own name, which the desktop Settings page shows under
/// [`DISPLAY_NAME`].
pub const MODULE_NAME: &str = "Motor";

pub fn manifest(module_id: &str) -> ModuleManifest {
    build_manifest(module_id, None)
}

#[doc(hidden)]
pub fn manifest_with_config(module_id: &str, config: &Config) -> ModuleManifest {
    build_manifest(module_id, Some(config))
}

fn capabilities(config: Option<&Config>) -> CapabilityDeclarations {
    let mut provides = vec![
        CAPABILITY.into(),
        "doctor/v1".into(),
        MACOS_CAPABILITY.into(),
        WINDOWS_CAPABILITY.into(),
        OFFLINE_CAPABILITY.into(),
        FLOW_SCOPES_CAPABILITY.into(),
        RETURN_CAPABILITY.into(),
        RETURN_CHUNKED_CAPABILITY.into(),
        motor_protocol::RETURN_LARGE_CAPABILITY.into(),
        motor_protocol::SUBMISSION_KEY_CAPABILITY.into(),
        motor_protocol::PROGRESS_CAPABILITY.into(),
        subc_protocol::peer::OPERATOR_APP_CAPABILITY.into(),
        // Route admission uses the principal; attribution uses the session and
        // scope. Neither reads the bind identity's project fields, so the daemon
        // can omit them.
        subc_protocol::scope::BIND_NO_PROJECT_CAPABILITY.into(),
    ];
    if let Some(config) = config {
        if config.memory_sizes {
            provides.push(motor_protocol::MEMORY_CAPABILITY.into());
        }
        if config.allow_named_ignored_files {
            provides.push(cortexkit_exec_remote_types::NAMED_IGNORED_FILES_CAPABILITY.into());
        }
        if config.network_routing {
            provides.push(NETWORK_CAPABILITY.into());
        }
    }
    // Flow scopes are routed only to modules that say they can handle them.
    CapabilityDeclarations {
        provides,
        requires: vec![],
        must_never_reach: vec![],
    }
}

fn build_manifest(module_id: &str, config: Option<&Config>) -> ModuleManifest {
    ModuleManifest::builder(module_id, env!("CARGO_PKG_VERSION"))
        .display_name(Some(DISPLAY_NAME.into()))
        .expect("the display name is a valid constant")
        .module_name(Some(MODULE_NAME.into()))
        .expect("the module name is a valid constant")
        .icon(ICON)
        .expect("the icon is a valid constant")
        .trust_tier(Some(TrustTier::FirstParty))
        // Jobs run on the build servers, never on the caller's computer. The
        // daemon marks a module as first party only if it says so.
        .hosts_third_party_code(false)
        .protocol_ver(subc_protocol::PROTOCOL_VERSION)
        .capabilities(Some(capabilities(config)))
        .provider_declarations(Some(crate::vault::declarations()))
        .ready(config.is_some())
        .bindings(Some(Bindings {
            storage: StorageBinding {
                kind: StorageKind::Sqlite,
                scope: StorageScope::Project,
                owns_schema: true,
            },
            vault_grants: Vec::new(),
            identity: IdentityBinding {
                requires: Vec::new(),
                optional: Vec::new(),
            },
        }))
        .provides(vec![ProviderRole::ManagementSurface {
            concurrency: Concurrency::StatelessParallel,
            operations: OPERATIONS
                .iter()
                .map(|name| ManagementOperation {
                    name: (*name).into(),
                    kind: if matches!(*name, "exec.status" | ELIGIBILITY_OP) {
                        ManagementOperationKind::Query
                    } else {
                        ManagementOperationKind::Mutate
                    },
                    description: None,
                })
                .collect(),
            config_schema: json!({"type":"object"}),
            observability: Vec::new(),
            identity_scope: Vec::new(),
        }])
        .provenance(Some(build_provenance_from_build_facts(
            option_env!("CK_BUILD_GIT_SHA"),
            option_env!("CK_BUILD_GIT_STATUS"),
            option_env!("CK_BUILD_LOCK_DIGEST"),
        )))
        .build()
}

fn build_provenance_from_build_facts(
    revision: Option<&str>,
    git_status: Option<&str>,
    lock_digest: Option<&str>,
) -> subc_protocol::manifest::ManifestProvenance {
    use subc_protocol::manifest::{build_provenance_from_source, BuildGitShaSource, GitTreeState};

    let revision = revision.filter(|revision| !revision.is_empty());
    let source = match (revision, git_status) {
        (Some(revision), Some("clean")) => BuildGitShaSource::Git {
            revision,
            tree_state: GitTreeState::Clean,
        },
        (Some(revision), Some("dirty")) => BuildGitShaSource::Git {
            revision,
            tree_state: GitTreeState::Dirty,
        },
        (Some(_), _) => BuildGitShaSource::NeverDerived,
        (None, _) => BuildGitShaSource::NoGitDir,
    };

    let lock_digest = lock_digest.filter(|digest| !digest.is_empty());
    // The module builds this manifest when it registers, so a fact in an
    // unexpected form (a SHA-256 object format repository, say) must not stop
    // ck-motor from starting: declare the revision as never derived instead.
    build_provenance_from_source(source, lock_digest, None).unwrap_or_else(|_| {
        build_provenance_from_source(BuildGitShaSource::NeverDerived, None, None)
            .expect("provenance without facts is always well formed")
    })
}

#[cfg(test)]
mod provenance_tests {
    use super::build_provenance_from_build_facts;
    use subc_protocol::manifest::BuildGitShaAbsenceReason;

    const REVISION: &str = "0123456789abcdef0123456789abcdef01234567";
    const LOCK_DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn build_facts_map_clean_dirty_and_missing_git_to_provenance() {
        let clean =
            build_provenance_from_build_facts(Some(REVISION), Some("clean"), Some(LOCK_DIGEST));
        assert_eq!(clean.build_git_sha.as_deref(), Some(REVISION));
        assert!(clean.build_git_sha_absence_reason.is_none());
        assert_eq!(clean.build_lock_digest.as_deref(), Some(LOCK_DIGEST));

        let dirty =
            build_provenance_from_build_facts(Some(REVISION), Some("dirty"), Some(LOCK_DIGEST));
        assert!(dirty.build_git_sha.is_none());
        assert_eq!(
            dirty.build_git_sha_absence_reason,
            Some(BuildGitShaAbsenceReason::DeclinedDirty)
        );

        let no_git = build_provenance_from_build_facts(None, None, Some(LOCK_DIGEST));
        assert!(no_git.build_git_sha.is_none());
        assert_eq!(
            no_git.build_git_sha_absence_reason,
            Some(BuildGitShaAbsenceReason::NoGitDir)
        );

        // A 64-character revision (SHA-256 object format) is not a valid
        // build_git_sha; it must degrade to never-derived, not panic.
        let sha256_revision = "0".repeat(64);
        let odd = build_provenance_from_build_facts(
            Some(&sha256_revision),
            Some("clean"),
            Some(LOCK_DIGEST),
        );
        assert!(odd.build_git_sha.is_none());
        assert_eq!(
            odd.build_git_sha_absence_reason,
            Some(BuildGitShaAbsenceReason::NeverDerived)
        );
    }
}

#[derive(Clone)]
pub struct Handler {
    config: Config,
    managed: Option<Arc<Managed>>,
    module_id: String,
    motor: Arc<OnceLock<Motor>>,
    module_secrets: Option<Arc<dyn crate::vault::ModuleSecrets>>,
    account_tokens: Option<Arc<crate::AccountTokens>>,
    routes: Arc<Mutex<HashMap<RouteHandle, RouteBindRequest>>>,
    /// Jobs started by direct routes, keyed to the route that started them. The
    /// route handle is the daemon's own stamp for a bound route on this
    /// connection. This fast path needs no secret; other direct routes must
    /// prove access with the per-job secret whose hash is in storage.
    direct_jobs: Arc<Mutex<HashMap<Uuid, RouteHandle>>>,
    module_handle: Arc<Mutex<Option<ModuleHandle>>>,
    module_handle_installed: Arc<tokio::sync::Notify>,
    pool_fallbacks: Arc<PoolFallbacks>,
    startup_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    startup_error: Arc<Mutex<Option<String>>>,
    storage_state: Arc<tokio::sync::watch::Sender<StorageState>>,
    storage_ready_deadline: std::time::Duration,
    /// Lets tests advance storage opens one attempt at a time.
    #[cfg(test)]
    storage_gate: Option<Arc<tokio::sync::Semaphore>>,
    #[cfg(test)]
    storage_open_attempts: Arc<std::sync::atomic::AtomicUsize>,
    health_cache: Arc<Mutex<crate::health_cache::HealthCache>>,
    health_sampler: Arc<Mutex<crate::health_cache::Sampler>>,
    eligibility: Arc<Mutex<eligibility::Eligibility>>,
    write_engram_catalog: bool,
}

struct Managed {
    declaration: Declaration,
    storage_root: OnceLock<PathBuf>,
    applied: Mutex<Option<AppliedSettings>>,
    delivery_error: Mutex<Option<String>>,
    /// How often the daemon was asked again for the first settings.
    asked_again: std::sync::atomic::AtomicU32,
    catalog: tokio::sync::Mutex<()>,
}

struct AppliedSettings {
    config: Config,
}
pub(crate) fn module_data_dir(module_id: &str) -> io::Result<PathBuf> {
    Ok(crate::config::data_home()?
        .join("cortexkit")
        .join(module_id))
}

impl Handler {
    pub fn set_module_handle(&self, handle: ModuleHandle) {
        *self.module_handle.lock().unwrap() = Some(handle);
        self.module_handle_installed.notify_one();
    }

    fn pool_metrics(&self) -> Value {
        let mut pools = serde_json::Map::new();
        pools.insert(
            "long_held_fallbacks_total".into(),
            json!(self.pool_fallbacks.total.load(Ordering::Relaxed)),
        );
        let handle = self.module_handle.lock().unwrap();
        let Some(handle) = handle.as_ref() else {
            return Value::Object(pools);
        };
        for snapshot in handle.request_pool_snapshots() {
            let name = match snapshot.pool {
                RequestPool::Default => "default",
                RequestPool::LongHeld => "long_held",
                _ => continue,
            };
            pools.insert(
                name.into(),
                json!({
                    "in_use": snapshot.in_use, "limit": snapshot.limit,
                    "waiting": snapshot.waiting,
                    "oldest_wait_ms": snapshot.oldest_wait.map(|age| age.as_millis() as u64),
                }),
            );
        }
        Value::Object(pools)
    }

    fn record_pool_fallback(&self, op: &str, body: &[u8]) {
        let op = match op {
            "exec.run" => "exec.run",
            "exec.attach" => "exec.attach",
            _ => return,
        };
        // Reuse the frame reader's deterministic classifier after decoding the
        // operation here, so unexpected envelope order is visible without
        // adding JSON decoding to the frame reader.
        if request_class(body).pool == RequestPool::Default {
            self.pool_fallbacks
                .record(op, body, std::time::Instant::now());
        }
    }

    pub fn new(config: Config) -> Self {
        let health_cache = crate::health_cache::HealthCache::default();
        Self {
            config,
            managed: None,
            module_id: DEFAULT_MODULE_ID.into(),
            motor: Arc::new(OnceLock::new()),
            module_secrets: None,
            account_tokens: None,
            routes: Arc::new(Mutex::new(HashMap::new())),
            direct_jobs: Arc::new(Mutex::new(HashMap::new())),
            module_handle: Arc::new(Mutex::new(None)),
            module_handle_installed: Arc::default(),
            pool_fallbacks: Arc::new(PoolFallbacks::default()),
            startup_task: Arc::new(Mutex::new(None)),
            startup_error: Arc::new(Mutex::new(None)),
            storage_state: Arc::new(tokio::sync::watch::Sender::new(StorageState::NotStarted)),
            storage_ready_deadline: STORAGE_READY_DEADLINE,
            #[cfg(test)]
            storage_gate: None,
            #[cfg(test)]
            storage_open_attempts: Arc::default(),
            health_cache: Arc::new(Mutex::new(health_cache)),
            health_sampler: Arc::new(Mutex::new(crate::health_cache::Sampler::default())),
            eligibility: Arc::default(),
            write_engram_catalog: false,
        }
    }
    pub fn with_managed_settings(mut self, user_file: PathBuf) -> io::Result<Self> {
        self.managed = Some(Arc::new(Managed {
            declaration: Declaration::new(user_file, &self.config.worktree_roots)?,
            storage_root: OnceLock::new(),
            applied: Mutex::new(None),
            delivery_error: Mutex::new(None),
            asked_again: std::sync::atomic::AtomicU32::new(0),
            catalog: tokio::sync::Mutex::new(()),
        }));
        Ok(self)
    }

    /// What a direct caller reads while `admit_direct_exec` is off.
    fn direct_refusal(&self) -> String {
        crate::setting_refusals::direct_exec_off(&format!(
            "{} refuses direct binds",
            self.module_id
        ))
    }

    fn current_config(&self) -> Config {
        self.managed
            .as_ref()
            .and_then(|managed| {
                managed
                    .applied
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|settings| settings.config.clone())
            })
            .unwrap_or_else(|| self.config.clone())
    }

    pub fn with_engram_catalog(mut self) -> Self {
        self.write_engram_catalog = true;
        self
    }
    pub fn with_module_id(mut self, module_id: impl Into<String>) -> Self {
        self.module_id = module_id.into();
        self
    }
    /// Serve with an already open `Motor` instead of opening one from the
    /// daemon's storage descriptor, so tests can drive this handler against an
    /// in-process runner.
    #[cfg(test)]
    pub(crate) fn with_motor(self, motor: Motor) -> Self {
        let _ = self.motor.set(motor);
        self.storage_state.send_replace(StorageState::Ready);
        self
    }
    #[cfg(test)]
    pub(crate) fn with_storage_gate(mut self, gate: Arc<tokio::sync::Semaphore>) -> Self {
        self.storage_gate = Some(gate);
        self
    }
    #[cfg(test)]
    pub(crate) fn with_storage_ready_deadline(mut self, deadline: std::time::Duration) -> Self {
        self.storage_ready_deadline = deadline;
        self
    }
    pub fn with_module_secrets(mut self, resolver: Arc<dyn crate::vault::ModuleSecrets>) -> Self {
        self.module_secrets = Some(resolver);
        self
    }
    pub fn with_account_tokens(mut self, tokens: Arc<crate::AccountTokens>) -> Self {
        self.account_tokens = Some(tokens);
        self
    }
    pub async fn shutdown(&self) {
        let startup = self.startup_task.lock().unwrap().take();
        if let Some(startup) = startup {
            startup.abort();
            let _ = startup.await;
            // An aborted open will never finish, so release any waiting
            // request now instead of at its deadline.
            self.storage_state.send_if_modified(|state| {
                let aborted = *state == StorageState::Opening;
                if aborted {
                    *state = StorageState::NotStarted;
                }
                aborted
            });
        }
        let sampler = self.health_sampler.lock().unwrap().0.take();
        if let Some(sampler) = sampler {
            sampler.abort();
            let _ = sampler.await;
        }
        if let Ok(motor) = self.initialized() {
            motor.shutdown_hosted().await;
            let motor = motor.clone();
            match tokio::task::spawn_blocking(move || motor.shutdown_storage()).await {
                Ok(Ok(())) => {}
                result => tracing::error!(
                    ?result,
                    "storage shutdown export failed; run ck-motor store-checkpoint before rollback"
                ),
            }
        }
    }
    fn storage_root(&self, ack: &ModuleHelloAckBody) -> io::Result<PathBuf> {
        self.storage_root_with_data_dir(ack, module_data_dir)
    }
    fn storage_root_with_data_dir(
        &self,
        ack: &ModuleHelloAckBody,
        data_dir_for_module: impl FnOnce(&str) -> io::Result<PathBuf>,
    ) -> io::Result<PathBuf> {
        match &ack.storage {
            Some(value) => {
                let descriptor: StorageDescriptor =
                    serde_json::from_value(value.clone()).map_err(io::Error::other)?;
                match descriptor.backend {
                    StorageBackend::Sqlite { path } => {
                        // This suffix identifies ck-motor's store format, not its module ID;
                        // SUBC can move the data folder while the SQLite file name stays stable.
                        Ok(PathBuf::from(format!("{path}.ck-motor")))
                    }
                    _ => Err(io::Error::other(format!(
                        "{} requires SQLite module storage",
                        self.module_id
                    ))),
                }
            }
            None => Ok(data_dir_for_module(&self.module_id)?.join(&self.config.runner_instance)),
        }
    }
    fn startup_failed(&self, detail: String) {
        log_startup_error(&detail);
        *self.startup_error.lock().unwrap() = Some(detail);
    }
    fn start_storage(&self, root: PathBuf, config: Config) {
        let mut task = self.startup_task.lock().unwrap();
        if self.motor.get().is_some()
            || self.store_damage().is_some()
            || task.as_ref().is_some_and(|task| !task.is_finished())
        {
            return;
        }
        self.storage_state.send_replace(StorageState::Opening);
        let handler = self.clone();
        *task = Some(tokio::spawn(async move {
            handler
                .initialize_storage(root, module_data_dir(&handler.module_id), config)
                .await;
            // Even with a damaged store, the daemon must route callers to the
            // module so they get its final refusal instead of waiting forever.
            handler.advertise_storage_ready().await;
        }));
    }

    async fn initialize_storage(
        &self,
        root: PathBuf,
        catalog_data_dir: io::Result<PathBuf>,
        config: Config,
    ) {
        let mut retries = StartupRetries::new();
        loop {
            #[cfg(test)]
            if let Some(gate) = &self.storage_gate {
                gate.acquire().await.unwrap().forget();
            }
            let open_config = config.clone();
            let path = root.clone();
            let opened = tokio::task::spawn_blocking(move || Motor::open(open_config, &path)).await;
            #[cfg(test)]
            self.storage_open_attempts.fetch_add(1, Ordering::Relaxed);
            match opened.unwrap_or_else(|error| Err(io::Error::other(error))) {
                Ok(mut motor) => {
                    if let Some(resolver) = &self.module_secrets {
                        motor = motor.with_module_secrets(resolver.clone());
                    }
                    if let Some(tokens) = &self.account_tokens {
                        motor = motor.with_account_tokens(tokens.clone());
                    }
                    motor.resume_finishes().await;
                    if self.write_engram_catalog {
                        // Catalog I/O must not delay readiness on a slow data volume.
                        let module_id = self.module_id.clone();
                        let data_dir = catalog_data_dir;
                        let catalog_root = root.clone();
                        drop(tokio::task::spawn_blocking(move || {
                            crate::engram_catalog::write_best_effort(
                                &module_id,
                                data_dir,
                                &catalog_root,
                            )
                        }));
                    }
                    self.motor.set(motor).ok();
                    self.start_health_sampler();
                    *self.startup_error.lock().unwrap() = None;
                    self.storage_state.send_replace(StorageState::Ready);
                    return;
                }
                Err(error) => {
                    let detail = if error.kind() == io::ErrorKind::WouldBlock {
                        "storage_lease_busy: another process owns module storage".into()
                    } else {
                        format!("storage_open_failed: {error}")
                    };
                    retries.log(&detail);
                    *self.startup_error.lock().unwrap() = Some(detail);
                    if let Some(damage) = StoreDamage::from_error(&error) {
                        self.storage_state
                            .send_replace(StorageState::Failed(damage));
                        return;
                    }
                }
            }
            retries.wait().await;
        }
    }

    async fn advertise_storage_ready(&self) {
        // HELLO_ACK can start an unmanaged open before registration returns
        // the handle. Don't miss the readiness update if storage opens first.
        let handle = loop {
            if let Some(handle) = self.handle_for_catalog() {
                break handle;
            }
            self.module_handle_installed.notified().await;
        };
        let mut retries = StartupRetries::new();
        let mut restore_catalog = false;
        loop {
            let result = async {
                let _catalog = match &self.managed {
                    Some(managed) => Some(managed.catalog.lock().await),
                    None => None,
                };
                if restore_catalog {
                    // The SDK won't send readiness while the current catalog is
                    // uncertain. Re-publish it under the settings' lock so we
                    // can't undo a settings change.
                    let current = match &self.managed {
                        Some(managed) => capabilities(
                            managed
                                .applied
                                .lock()
                                .unwrap()
                                .as_ref()
                                .map(|settings| &settings.config),
                        ),
                        None => capabilities(None),
                    };
                    handle
                        .catalog_update_with_capabilities(
                            manifest(&self.module_id).provides,
                            current,
                        )
                        .await?;
                    restore_catalog = false;
                }
                handle.set_ready(true).await
            }
            .await;
            match result {
                Ok(()) => return,
                Err(error) => {
                    restore_catalog |= matches!(
                        error,
                        CatalogUpdateError::Timeout | CatalogUpdateError::Protocol(_)
                    );
                    retries.log(&format!(
                        "could not advertise Remote Builds readiness: {error}"
                    ));
                }
            }
            retries.wait().await;
        }
    }

    fn store_damage(&self) -> Option<StoreDamage> {
        match *self.storage_state.borrow() {
            StorageState::Failed(damage) => Some(damage),
            _ => None,
        }
    }

    /// The client library retries an unanswered request, but not an explicit
    /// error from the service or a failed catalog update. Either can happen
    /// during startup and leave all builds blocked until a setting changes.
    fn ask_again_for_first_settings(&self) {
        let Some(managed) = &self.managed else {
            return;
        };
        let Some(handle) = self.handle_for_catalog() else {
            return;
        };
        if managed.applied.lock().unwrap().is_some() {
            return;
        }
        let asked = managed
            .asked_again
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let wait = std::time::Duration::from_secs((1_u64 << asked.min(6)).min(60));
        let managed = Arc::clone(managed);
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            if managed.applied.lock().unwrap().is_none() {
                handle.refresh_config();
            }
        });
    }

    fn handle_for_catalog(&self) -> Option<ModuleHandle> {
        self.module_handle.lock().unwrap().clone()
    }
    /// For the tests that need a runner, which run only on Unix.
    #[cfg(all(test, unix))]
    pub(crate) fn start_health_sampler_for_test(&self) {
        self.start_health_sampler();
    }
    fn start_health_sampler(&self) {
        let mut sampler = self.health_sampler.lock().unwrap();
        if sampler.0.is_some() {
            return;
        }
        let motor = self.motor.get().expect("storage initialized").clone();
        let cache = Arc::clone(&self.health_cache);
        let account = eligibility::AccountSampler {
            motor: motor.clone(),
            tokens: self.account_tokens.clone(),
            config: self.config.clone(),
            health: Arc::clone(&cache),
            eligibility: Arc::clone(&self.eligibility),
            managed: self.managed.clone(),
            module_handle: Arc::clone(&self.module_handle),
            module_id: self.module_id.clone(),
        };
        sampler.0 = Some(tokio::spawn(async move {
            let jobs = async {
                let mut interval = tokio::time::interval(crate::health_cache::REFRESH_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    let jobs = tokio::time::timeout(
                        crate::health_cache::SAMPLE_TIMEOUT,
                        motor.machine_jobs_health(),
                    )
                    .await
                    .ok();
                    let mut cache = cache.lock().unwrap();
                    cache.update(None, tokio::time::Instant::now());
                    cache.jobs = jobs;
                }
            };
            tokio::join!(jobs, account.run());
        }));
    }

    fn eligibility_reply(&self) -> io::Result<HandlerOutcome> {
        let identity = self.account_tokens.as_ref().map(|tokens| tokens.identity());
        let revision = identity.as_ref().map_or(0, |identity| identity.revision);
        response(
            self.eligibility
                .lock()
                .unwrap()
                .reply(revision, crate::storage::now_ms()),
        )
    }
    fn attribution(&self, handle: RouteHandle, preset: Option<String>) -> Option<JobAttribution> {
        let routes = self.routes.lock().unwrap();
        let route = routes.get(&handle)?;
        let scope = route.scope.as_ref()?;
        Some(JobAttribution {
            session: route.identity.session.clone(),
            preset,
            scope_ref: scope.scope_ref.clone(),
            scope_epoch: scope.scope_epoch,
        })
    }
}
/// The refusal reason a direct `exec.run` gets when its timeout is missing or
/// over [`Config::direct_exec_max_timeout_secs`].
pub const DIRECT_TIMEOUT_REFUSED: &str = "direct_timeout_refused";

/// Why a direct run's timeout is unacceptable, or `None` when it is within the
/// cap. A disconnected caller may never return with its secret, so the runner's
/// deadline still bounds the job. The CLI uses the same refusal text locally.
pub fn direct_timeout_refusal(timeout: Option<u64>, cap: u64) -> Option<String> {
    const WHY: &str = "a disconnected direct caller may not return with its secret, so the job must have a deadline";
    match timeout {
        None => Some(format!(
            "a direct exec.run needs a timeout of at most {cap} seconds: {WHY}"
        )),
        Some(timeout) if timeout > cap => Some(format!(
            "timeout {timeout} seconds exceeds the direct-job cap of {cap} seconds: {WHY}"
        )),
        Some(_) => None,
    }
}

/// The error code for a direct `ck motor run --hosted` this ck-motor can't
/// serve, because it has no broker URL or no broker token source. Nothing was
/// created; the CLI exits with its bad-arguments status.
pub(crate) const HOSTED_TEST_UNAVAILABLE: &str = "motor_hosted_test_unavailable";
/// The error code of a direct attach to a job that has ended, when its output can't
/// be fetched for now. The message says all of it.
pub(crate) const OUTPUT_UNAVAILABLE: &str = "motor_output_unavailable";

/// How a direct attach ended, for its caller.
fn attach_outcome(result: io::Result<()>) -> io::Result<HandlerOutcome> {
    match result {
        Ok(()) => Ok(HandlerOutcome::Streamed),
        Err(error) if crate::motor::OutputUnavailable::of(&error).is_some() => {
            Ok(HandlerOutcome::Error {
                code: OUTPUT_UNAVAILABLE.into(),
                message: error.to_string(),
            })
        }
        Err(error) => Err(error),
    }
}

/// What a direct caller gets for a job its route did not start. The bytes are
/// the same whether the job belongs to another caller or does not exist, so a
/// direct caller can't learn which job IDs are live.
/// The CortexKit core's reserved module id. Its former id, `prefrontal-core`, is
/// retired and refused like any other module.
fn is_prefrontal(module_id: &str) -> bool {
    module_id == "prefrontal"
}

fn is_desktop_route(request: &RouteBindRequest) -> bool {
    matches!(request.principal, Some(Principal::Direct))
        && request
            .peer
            .operator_app
            .as_ref()
            .is_some_and(|stamp| stamp.app == "alfonso-desktop")
}

/// A local program that only wants the list of builds, see
/// [`crate::motor::builds::HARNESS`].
fn is_list_route(request: &RouteBindRequest) -> bool {
    matches!(request.principal, Some(Principal::Direct))
        && request.identity.harness == crate::motor::builds::HARNESS
}

fn direct_job_not_found(module_id: &str) -> HandlerOutcome {
    HandlerOutcome::Error {
        code: "motor_job_not_found".into(),
        message: format!("{module_id} has no such job for this caller"),
    }
}

impl Handler {
    /// Why this ck-motor can't send a direct job straight to a hosted lease,
    /// or `None` when it can. It needs a broker token source able to mint a
    /// bearer. The account vault works with the production broker, which is
    /// used when no `broker_url` is set, the same as ordinary Linux routing.
    /// The fake token works only outside the main runner instance and with an
    /// explicit `broker_url`, so a test instance never sends a fake bearer to
    /// the production broker.
    fn hosted_test_unavailable(&self) -> Option<String> {
        match self.config.broker_token_source {
            crate::config::BrokerTokenSource::CkAccount if self.account_tokens.is_none() => {
                Some(format!(
                    "{} has no account token source, so it cannot run a job on a hosted runner",
                    self.module_id
                ))
            }
            crate::config::BrokerTokenSource::Fake if self.config.broker_url.is_none() => {
                Some(format!(
                    "{} uses the fake broker token but has no broker_url configured, so it cannot run a job on a hosted runner",
                    self.module_id
                ))
            }
            _ => None,
        }
    }
    /// Requests on a route the daemon attested as `Principal::Direct`. Enabling
    /// `admit_direct_exec` permits these local non-agent callers to start jobs and
    /// attach to, cancel or check jobs their route started or whose secret they
    /// hold, plus the store-free hosted operator checks, listing this
    /// computer's builds, putting one waiting build before its project's others
    /// and cancelling any of the builds.
    async fn handle_direct(
        &self,
        ctx: RequestCtx,
        envelope: Envelope,
        config: Config,
    ) -> io::Result<HandlerOutcome> {
        let route = ctx.route_handle();
        let op = envelope.op.as_str();
        if !matches!(
            op,
            "exec.run"
                | "exec.attach"
                | "exec.cancel"
                | "exec.status"
                | "hosted.check"
                | "hosted.fence_probe"
                | crate::motor::first::OPERATION
                | crate::motor::builds::OPERATION
                | crate::motor::cancel_any::OPERATION
                | crate::motor::find_job::OPERATION
        ) {
            return Ok(HandlerOutcome::Error {
                code: "motor_op_not_permitted_for_principal".into(),
                message: format!("{} refuses {op} for direct", self.module_id),
            });
        }
        if !matches!(op, "hosted.check" | "hosted.fence_probe") {
            // Job operations read the store; wait for startup to open
            // it so the `initialized` calls below find it.
            if let Err(error) = self.ready().await {
                return self.store_refusal(&ctx, op, error).await;
            }
        }
        let owned = |id: Uuid| self.direct_jobs.lock().unwrap().get(&id) == Some(&route);
        fn parse<T: serde::de::DeserializeOwned>(params: Value) -> io::Result<T> {
            serde_json::from_value(params).map_err(io::Error::other)
        }
        match op {
            "hosted.check" => response(
                crate::hosted::check::check(self.account_tokens.as_ref(), &self.config).await,
            ),
            "hosted.fence_probe" => response(
                crate::hosted::fence_probe::run(
                    self.config.clone(),
                    self.account_tokens.clone(),
                    parse(envelope.params)?,
                )
                .await?,
            ),
            // No job secret: the operation reveals no output and changes only
            // the order among the project's own waiting builds.
            crate::motor::first::OPERATION => {
                let request: crate::motor::first::Request = parse(envelope.params)?;
                operator_reply(self.initialized()?.put_first(&request.job_id).await)
            }
            crate::motor::builds::OPERATION => {
                response(self.initialized()?.builds(&parse(envelope.params)?))
            }
            // No job secret: all programs of this user already count as one
            // direct caller, and whoever started the build may be gone.
            crate::motor::cancel_any::OPERATION => {
                let request: crate::motor::cancel_any::Request = parse(envelope.params)?;
                operator_reply(self.initialized()?.cancel_any(&request.job_id).await)
            }
            // No job secret: `hosted.list` shows whole job IDs too.
            crate::motor::find_job::OPERATION => {
                let request: crate::motor::find_job::Request = parse(envelope.params)?;
                operator_reply(self.initialized()?.find_job(&request.job_id))
            }
            "exec.run" => {
                #[derive(Deserialize, Default)]
                struct SpillOptions {
                    #[serde(default)]
                    allow_spill: bool,
                    /// `ck motor run --hosted`: send this job straight to a
                    /// hosted lease. Only this direct route reads it; the
                    /// agent route's request parser ignores the key.
                    #[serde(default)]
                    hosted: bool,
                    /// Operator-only placement, ignored by the agent route.
                    #[serde(default)]
                    boat_only: bool,
                    placement: Option<motor_lease::Placement>,
                }
                let spill: SpillOptions = parse(envelope.params.clone())?;
                let returns: crate::ReturnOptions = parse(envelope.params.clone())?;
                let request: RunRequest = match serde_json::from_value(envelope.params) {
                    Ok(request) => request,
                    Err(error) => {
                        return Ok(HandlerOutcome::Error {
                            code: "invalid_params".into(),
                            message: error.to_string(),
                        })
                    }
                };
                if let Some(refusal) = return_cap_refusal(&request) {
                    return Ok(refusal);
                }
                if spill.placement.as_ref().is_some_and(|placement| {
                    !crate::hosted::valid_hint(placement)
                        || !matches!(request.platform, None | Some(Platform::Linux))
                        || spill.hosted
                        || spill.boat_only
                        || spill.allow_spill
                }) {
                    return Ok(HandlerOutcome::Error {
                        code: "invalid_params".into(),
                        message: "placement requires a valid HOST/VM and a Linux job without other placement flags".into(),
                    });
                }
                let max_timeout = config.direct_exec_max_timeout_secs;
                let motor = self.initialized()?.with_request_config(config);
                let secret = crate::direct_secret::DirectSecret::mint()?;
                if request.submission_key.is_some() {
                    let stream = motor.refuse_authorized(
                        RefusalReason::RequestRejected,
                        Some("submission_key_requires_attested_caller".into()),
                        Some(secret.hash()),
                        crate::storage::history::Pending::new(
                            &request,
                            "direct",
                            crate::storage::now_ms(),
                        ),
                    )?;
                    pump_direct_secret(&ctx, stream, Some(secret)).await?;
                    return Ok(HandlerOutcome::Streamed);
                }
                if spill.boat_only {
                    if let Some(message) = motor.boat_only_refusal(&request) {
                        return Ok(HandlerOutcome::Error {
                            code: "boat_only_ineligible".into(),
                            message: message.into(),
                        });
                    }
                }
                if spill.hosted || spill.boat_only {
                    if let Some(message) = self.hosted_test_unavailable() {
                        return Ok(HandlerOutcome::Error {
                            code: HOSTED_TEST_UNAVAILABLE.into(),
                            message,
                        });
                    }
                }
                if let Some(detail) = direct_timeout_refusal(request.timeout, max_timeout) {
                    let stream = motor.refuse_authorized(
                        RefusalReason::RequestRejected,
                        Some(format!("{DIRECT_TIMEOUT_REFUSED}: {detail}")),
                        Some(secret.hash()),
                        crate::storage::history::Pending::new(
                            &request,
                            "direct",
                            crate::storage::now_ms(),
                        ),
                    )?;

                    pump_direct_secret(&ctx, stream, Some(secret)).await?;
                    return Ok(HandlerOutcome::Streamed);
                }
                let stream = if let Some(placement) = spill.placement {
                    motor.run_direct_pinned(
                        request,
                        self.attribution(route, envelope.preset),
                        returns,
                        Some(secret.hash()),
                        placement,
                    )?
                } else if spill.boat_only {
                    motor.run_direct_boat_only_authorized(
                        request,
                        self.attribution(route, envelope.preset),
                        returns,
                        secret.hash(),
                    )?
                } else {
                    motor.run_direct_authorized(
                        request,
                        self.attribution(route, envelope.preset),
                        returns,
                        spill.hosted,
                        spill.allow_spill,
                        secret.hash(),
                    )?
                };

                self.direct_jobs
                    .lock()
                    .unwrap()
                    .insert(stream.job_id, route);
                tracing::info!(caller = "direct", job_id = %stream.job_id, "direct job submitted");
                pump_direct_secret(&ctx, stream, Some(secret))
                    .await
                    .map(|()| HandlerOutcome::Streamed)
            }
            "exec.attach" => {
                let motor = self.initialized()?;
                let id = envelope
                    .params
                    .get("job_id")
                    .and_then(Value::as_str)
                    .and_then(|id| id.parse().ok());
                let Some(id) = id else {
                    return Ok(direct_job_not_found(&self.module_id));
                };
                if !owned(id) && !motor.direct_authorized(id, envelope.direct_secret.as_str()) {
                    return Ok(direct_job_not_found(&self.module_id));
                }
                let request: AttachRequest = parse(envelope.params)?;
                if motor.hosted_state(request.job_id).is_some() {
                    tracing::info!(job_id = %request.job_id, caller_principal = "direct",
                        route_id = ?route, "hosted caller attach requested");
                }
                attach_outcome(pump_direct(&ctx, self.initialized()?.attach(request)?).await)
            }
            "exec.cancel" => {
                let motor = self.initialized()?;
                let id = envelope
                    .params
                    .get("job_id")
                    .and_then(Value::as_str)
                    .and_then(|id| id.parse().ok());
                let Some(id) = id else {
                    return Ok(direct_job_not_found(&self.module_id));
                };
                if !owned(id) && !motor.direct_authorized(id, envelope.direct_secret.as_str()) {
                    return Ok(direct_job_not_found(&self.module_id));
                }
                let request: CancelRequest = parse(envelope.params)?;
                tracing::info!(caller = "direct", job_id = %request.job_id, "direct job cancel requested");
                response(self.initialized()?.cancel(request).await?)
            }
            _ => {
                // Aggregate runner status and disk reports describe every
                // caller's work, so a direct caller may ask only by job ID.
                let Some(id) = envelope.params.get("job_id") else {
                    return Ok(HandlerOutcome::Error {
                        code: "motor_op_not_permitted_for_principal".into(),
                        message: format!("{} refuses exec.status without a job_id for direct; a direct caller may check only its own jobs", self.module_id),
                    });
                };
                let Some(id) = id.as_str().and_then(|id| id.parse().ok()) else {
                    return Ok(direct_job_not_found(&self.module_id));
                };
                if !owned(id)
                    && !self
                        .initialized()?
                        .direct_authorized(id, envelope.direct_secret.as_str())
                {
                    return Ok(direct_job_not_found(&self.module_id));
                }
                direct_status_reply(
                    self.initialized()?,
                    id,
                    config.cancel_other_checkout_requires_force,
                )
                .await
            }
        }
    }
    pub(crate) fn initialized(&self) -> io::Result<&Motor> {
        self.motor.get().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                format!(
                    "{} unavailable: {}",
                    self.module_id,
                    self.startup_error
                        .lock()
                        .unwrap()
                        .as_deref()
                        .unwrap_or("module not initialized")
                ),
            )
        })
    }

    async fn store_refusal(
        &self,
        ctx: &RequestCtx,
        op: &str,
        error: io::Error,
    ) -> io::Result<HandlerOutcome> {
        let Some(damage) = self.store_damage() else {
            return Err(error);
        };
        let code = damage.refusal_code().into();
        let message = damage.message().into();
        if op == "exec.run" {
            // Return the ordinary terminal record without creating a job in
            // storage or promising a job that can be reattached.
            let terminal = TerminalRecord::new(
                Uuid::now_v7(),
                Outcome::RefusedBeforeStart {
                    reason: RefusalReason::Unknown(code),
                },
                0,
                0,
                0,
            )
            .with_ran(Ran::None)
            .with_refusal_detail(message);
            reply(ctx, StreamRecord::Terminal(terminal)).await?;
            Ok(HandlerOutcome::Streamed)
        } else {
            Ok(HandlerOutcome::Error { code, message })
        }
    }
    /// The open store, waiting up to the storage deadline while startup is
    /// still opening it. A failed startup, or one still opening at the
    /// deadline, is a `NotConnected` error, which `handle` reports as
    /// `motor_unavailable`.
    pub(crate) async fn ready(&self) -> io::Result<&Motor> {
        let mut state = self.storage_state.subscribe();
        let settled = tokio::time::timeout(
            self.storage_ready_deadline,
            state.wait_for(|state| *state != StorageState::Opening),
        )
        .await;
        if settled.is_err() {
            // Storage may have opened just as the deadline passed.
            if let Ok(motor) = self.initialized() {
                return Ok(motor);
            }
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!(
                    "{} unavailable: storage still opening after {} ms; retry later ({})",
                    self.module_id,
                    self.storage_ready_deadline.as_millis(),
                    self.startup_error
                        .lock()
                        .unwrap()
                        .as_deref()
                        .unwrap_or("first storage open has not finished")
                ),
            ));
        }
        self.initialized()
    }
    /// Waits for HELLO_ACK to start opening storage, then calls `ready`. Tests
    /// that send HELLO_ACK use it because they cannot tell when the serve task
    /// has handled it.
    #[cfg(test)]
    pub(crate) async fn storage_opened(&self) -> io::Result<&Motor> {
        let mut state = self.storage_state.subscribe();
        let _ = state
            .wait_for(|state| *state != StorageState::NotStarted)
            .await;
        self.ready().await
    }
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(alias = "method")]
    op: String,
    #[serde(default)]
    params: Value,
    // Kept as JSON until authorization, so malformed credentials receive the
    // same refusal as missing ones rather than a deserializer's error text.
    #[serde(default)]
    direct_secret: Value,
    /// AFT's selected preset is attribution, not a policy input to motor.
    #[serde(default)]
    preset: Option<String>,
}
#[async_trait]
impl ModuleHandler for Handler {
    fn request_pools(&self) -> RequestPools {
        RequestPools::new().with_long_held(LONG_HELD_LIMIT, request_class)
    }

    async fn on_hello_ack(&self, ack: &ModuleHelloAckBody) {
        if self.motor.get().is_some() {
            return;
        }
        let root = match self.storage_root(ack) {
            Ok(root) => root,
            Err(error) => {
                self.startup_failed(format!("invalid_storage_descriptor: {error}"));
                return;
            }
        };
        if let Some(managed) = &self.managed {
            let _ = managed.storage_root.set(root);
        } else {
            self.start_storage(root, self.config.clone());
        }
    }

    fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
        self.managed
            .as_ref()
            .map(|settings| settings.declaration.request())
    }

    async fn config_review(&self, request: ConfigReviewRequest) -> ConfigReviewReply {
        match &self.managed {
            Some(settings) => settings
                .declaration
                .review(&self.module_id, &request, &self.config),
            None => ConfigReviewReply::new(vec![], vec![]),
        }
    }

    async fn config_apply(&self, view: ConfigView) -> Result<(), Vec<String>> {
        let managed = self
            .managed
            .as_ref()
            .ok_or_else(|| vec!["managed settings are not enabled".into()])?;
        let config =
            managed
                .declaration
                .candidate(&self.module_id, view.effective, &self.config)?;
        let root = managed
            .storage_root
            .get()
            .ok_or_else(|| vec!["module storage is unavailable".into()])?;
        let _catalog = managed.catalog.lock().await;
        let (first, old_capabilities) = {
            let applied = managed.applied.lock().unwrap();
            (
                applied.is_none(),
                capabilities(applied.as_ref().map(|current| &current.config)),
            )
        };
        let new_capabilities = capabilities(Some(&config));
        if old_capabilities != new_capabilities {
            let handle = self
                .handle_for_catalog()
                .ok_or_else(|| vec!["missing module connection for catalog update".into()])?;
            handle
                .catalog_update_with_capabilities(
                    manifest(&self.module_id).provides,
                    new_capabilities,
                )
                .await
                .map_err(|error| {
                    self.ask_again_for_first_settings();
                    vec![format!(
                        "could not advertise Remote Builds capabilities: {error}"
                    )]
                })?;
        }
        *managed.applied.lock().unwrap() = Some(AppliedSettings {
            config: config.clone(),
        });
        if first {
            self.start_storage(root.clone(), config);
        }
        Ok(())
    }

    async fn config_files(&self) {
        self.startup_failed("the CortexKit service is too old for managed settings".into());
    }

    async fn on_config_state(&self, state: ConfigState) {
        if let Some(managed) = &self.managed {
            *managed.delivery_error.lock().unwrap() = match state {
                ConfigState::Failed { reasons, .. } => Some(reasons.join("; ")),
                ConfigState::ConfigGated { refusal, .. }
                | ConfigState::NotDeliveryTarget { refusal, .. }
                | ConfigState::AnchorPending { refusal, .. } => Some(refusal.message),
                _ => None,
            };
        }
    }

    async fn on_config_error(&self, error: ConfigError) {
        if let Some(managed) = &self.managed {
            *managed.delivery_error.lock().unwrap() = Some(error.to_string());
            if !matches!(error, ConfigError::Timeout) {
                self.ask_again_for_first_settings();
            }
        }
    }

    async fn on_bind(&self, request: &RouteBindRequest) -> BindDecision {
        if let Some(damage) = self.store_damage() {
            return BindDecision::reject(damage.refusal_code(), damage.message());
        }
        if self.managed.is_some() && self.motor.get().is_none() {
            return BindDecision::reject("motor_unavailable", "Remote Builds is not ready");
        }
        if matches!(&request.call_mode, subc_client_rs::CallMode::Unknown(_)) {
            return BindDecision::reject(
                "motor_call_mode_unsupported",
                format!("{} refuses an unknown call mode", self.module_id),
            );
        }
        match request.principal.as_ref() {
            Some(Principal::Reserved { module_id })
                if module_id == "aft" || is_prefrontal(module_id) => {}
            Some(Principal::Direct)
                if self.current_config().admit_direct_exec
                    || is_desktop_route(request)
                    || is_list_route(request) => {}
            Some(Principal::Direct) => {
                return BindDecision::reject(
                    "motor_direct_refused",
                    self.direct_refusal(),
                )
            }
            Some(Principal::Unverified) | None => {
                return BindDecision::reject(
                    "motor_unverified_refused",
                    format!("{} refuses unverified binds", self.module_id),
                )
            }
            Some(Principal::Reserved { module_id }) => {
                return BindDecision::reject(
                    "motor_principal_refused",
                    format!("{} refuses reserved:{module_id}; only reserved:aft and reserved:prefrontal may bind", self.module_id),
                )
            }
        }
        self.routes
            .lock()
            .unwrap()
            .insert(request.handle, request.clone());
        BindDecision::accept()
    }
    async fn on_route_gone(&self, handle: &RouteHandle) {
        self.routes.lock().unwrap().remove(handle);
        // A closed route's jobs keep running on the runner until they finish or
        // reach their timeout; a later route must present the job's secret.
        self.direct_jobs
            .lock()
            .unwrap()
            .retain(|_, owner| owner != handle);
    }
    async fn on_connection_end(&self, _end: ConnectionEnd) {
        self.shutdown().await;
        self.routes.lock().unwrap().clear();
        self.direct_jobs.lock().unwrap().clear();
    }
    async fn health(&self) -> HealthReport {
        self.health_answer().await.into_parts().0
    }
    async fn health_answer(&self) -> HealthAnswer {
        let damage = self.store_damage();
        let startup_error = self.startup_error.lock().unwrap().clone();
        let reason = startup_error.or_else(|| {
            if self.motor.get().is_none() {
                return Some(
                    if self
                        .managed
                        .as_ref()
                        .is_some_and(|settings| settings.applied.lock().unwrap().is_none())
                    {
                        "waiting for settings from the CortexKit service".into()
                    } else {
                        "module_not_initialized".into()
                    },
                );
            }
            None
        });
        let (mut report, causes) = self.health_cache.lock().unwrap().sample(
            tokio::time::Instant::now(),
            reason.as_deref(),
            damage,
        );
        // These counters describe this machine's module, not remote hosts.
        if let Some(serde_json::Value::Object(metrics)) = report.metrics.as_mut() {
            if let Some(settings) = &self.managed {
                let applied = settings.applied.lock().unwrap();
                metrics.insert(
                    "settings".into(),
                    json!({
                        "applied": applied.is_some(),
                        "pending_restart": [],
                        "error": *settings.delivery_error.lock().unwrap(),
                    }),
                );
            }
            metrics.insert("request_pools".into(), self.pool_metrics());
            metrics.insert(
                "unreachable_refusals_since_boot".into(),
                crate::diagnostics::health_metrics(),
            );
        }
        HealthAnswer::new(report).with_causes(causes)
    }
    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        let result = async {
            let envelope: Envelope = serde_json::from_slice(&body).map_err(io::Error::other)?;
            let config = self.current_config();
            let (principal, desktop, list_only) =
                self.routes.lock().unwrap().get(&ctx.route_handle()).map_or(
                    (None, false, false),
                    |route| {
                        (
                            route.principal.clone(),
                            is_desktop_route(route),
                            is_list_route(route),
                        )
                    },
                );
            if envelope.op == ELIGIBILITY_OP
                && match principal.as_ref() {
                    Some(Principal::Reserved { module_id }) => module_id == "aft",
                    Some(Principal::Direct) => config.admit_direct_exec || desktop,
                    _ => false,
                }
            {
                return self.eligibility_reply();
            }
            let module_id = match principal {
                Some(Principal::Reserved { module_id }) => module_id,
                // Only an enabled switch admits direct requests beyond the
                // Desktop eligibility query and the list of builds, even on an
                // already bound route. The list starts, changes and ends nothing.
                Some(Principal::Direct)
                    if config.admit_direct_exec
                        || (list_only && envelope.op == crate::motor::builds::OPERATION) =>
                {
                    self.record_pool_fallback(&envelope.op, &body);
                    return self.handle_direct(ctx, envelope, config).await;
                }
                Some(Principal::Direct) if desktop || list_only => {
                    return Ok(HandlerOutcome::Error {
                        code: "motor_direct_refused".into(),
                        message: self.direct_refusal(),
                    });
                }
                principal => {
                    let message = format!(
                        "{} requires an admitted reserved:aft or reserved:prefrontal route",
                        self.module_id
                    );
                    return Ok(HandlerOutcome::Error {
                        code: "motor_route_not_admitted".into(),
                        // The setting was turned off after this route was bound.
                        message: if principal == Some(Principal::Direct) {
                            crate::setting_refusals::direct_exec_off(&message)
                        } else {
                            message
                        },
                    });
                }
            };
            // AFT executes commands. Check the daemon-attested route principal
            // before parsing any op params.
            let permitted = match envelope.op.as_str() {
                "exec.run" | "exec.attach" | "exec.cancel" | "exec.status" => module_id == "aft",
                _ => false,
            };
            if !permitted {
                return Ok(HandlerOutcome::Error {
                    code: "motor_op_not_permitted_for_principal".into(),
                    message: format!(
                        "{} refuses {} for reserved:{module_id}",
                        self.module_id, envelope.op
                    ),
                });
            }
            self.record_pool_fallback(&envelope.op, &body);
            let motor = match self.ready().await {
                Ok(motor) => motor.with_request_config(config),
                Err(error) => return self.store_refusal(&ctx, &envelope.op, error).await,
            };
            let principal = format!("reserved:{module_id}");
            if matches!(
                envelope.op.as_str(),
                "exec.attach" | "exec.cancel" | "exec.status"
            ) {
                if let Some(id) = envelope
                    .params
                    .get("job_id")
                    .and_then(Value::as_str)
                    .and_then(|id| id.parse().ok())
                {
                    // A cancel of a job without a record is final as well: every job is
                    // recorded before it's sent, and its record outlives the job.
                    if !motor.submission_owned(id, &principal)
                        || (envelope.op == "exec.cancel" && !motor.records(id))
                    {
                        return Ok(HandlerOutcome::Error {
                            code: "motor_job_not_found".into(),
                            message: "job not found".into(),
                        });
                    }
                }
            }
            match envelope.op.as_str() {
                "exec.run" => {
                    let mut request: RunRequest = match serde_json::from_value(envelope.params) {
                        Ok(request) => request,
                        Err(error) => {
                            return Ok(HandlerOutcome::Error {
                                code: "invalid_params".into(),
                                message: error.to_string(),
                            })
                        }
                    };
                    if let Some(refusal) = return_cap_refusal(&request) {
                        return Ok(refusal);
                    }
                    if request.submission_key.is_some() {
                        let cursor = request.resume_from_seq;
                        let stream = tokio::select! {
                            stream = motor.submit_agent(
                                request,
                                self.attribution(ctx.route_handle(), envelope.preset),
                                &principal,
                            ) => stream?,
                            _ = ctx.cancelled() => return Ok(HandlerOutcome::Streamed),
                        };
                        crate::agent_route::pump_after(&ctx, stream, cursor).await?;
                        return Ok(HandlerOutcome::Streamed);
                    }
                    let returns = match crate::agent_route::take_return_request(&mut request) {
                        Ok(returns) => returns,
                        Err(crate::agent_route::ReturnRequestError::InvalidParams(message)) => {
                            return Ok(HandlerOutcome::Error {
                                code: "invalid_params".into(),
                                message,
                            });
                        }
                        Err(crate::agent_route::ReturnRequestError::Rejected(code)) => {
                            let stream = motor.refuse_agent(
                                RefusalReason::RequestRejected,
                                Some(code.into()),
                                &request,
                                &principal,
                            )?;
                            pump(&ctx, stream, 0).await?;
                            return Ok(HandlerOutcome::Streamed);
                        }
                    };
                    pump(
                        &ctx,
                        motor.run_agent_recorded(
                            request,
                            self.attribution(ctx.route_handle(), envelope.preset),
                            returns,
                            None,
                            &principal,
                        )?,
                        0,
                    )
                    .await
                    .map(|()| HandlerOutcome::Streamed)
                }
                "exec.attach" => {
                    let request: AttachRequest =
                        serde_json::from_value(envelope.params).map_err(io::Error::other)?;
                    if motor.hosted_state(request.job_id).is_some() {
                        tracing::info!(job_id = %request.job_id, caller_principal = %principal,
                            route_id = ?ctx.route_handle(), "hosted caller attach requested");
                    }
                    let from_seq = request.from_seq;
                    pump(&ctx, motor.attach(request)?, from_seq)
                        .await
                        .map(|()| HandlerOutcome::Streamed)
                }
                "exec.cancel" => response(
                    motor
                        .cancel(serde_json::from_value(envelope.params).map_err(io::Error::other)?)
                        .await?,
                ),
                "exec.status" => status_reply(&motor, &envelope.params).await,
                _ => Err(io::Error::other("unknown operation")),
            }
        }
        .await;
        match result {
            Ok(outcome) => outcome,
            Err(e) => HandlerOutcome::Error {
                code: if e.kind() == io::ErrorKind::InvalidInput {
                    "invalid_params"
                } else if e.kind() == io::ErrorKind::NotConnected && self.motor.get().is_none() {
                    "motor_unavailable"
                } else {
                    "exec_remote_error"
                }
                .into(),
                message: e.to_string(),
            },
        }
    }
}
fn return_cap_refusal(request: &RunRequest) -> Option<HandlerOutcome> {
    // The selected runner must still advertise a sufficient maximum before Run.
    motor_protocol::check_return_cap(request, motor_protocol::RETURN_LARGE_MAX_BYTES_CAP)
        .err()
        .map(|detail| HandlerOutcome::ErrorWithDetail {
            code: "invalid_params".into(),
            message: "return_max_bytes exceeds the runner maximum".into(),
            detail: serde_json::to_value(detail).expect("return cap refusal serializes"),
        })
}

#[cfg(test)]
mod return_large_tests {
    use super::*;

    #[test]
    fn large_returns_are_available_up_to_the_same_limit_on_every_platform() {
        for platform in [Platform::Linux, Platform::Windows, Platform::Macos] {
            let request = RunRequest::new("task", "/repo", "/repo", "true")
                .with_platform(platform)
                .with_return_chunked(true)
                .with_return_max_bytes(134_217_728);
            assert!(return_cap_refusal(&request).is_none());
            let Some(HandlerOutcome::ErrorWithDetail { code, detail, .. }) =
                return_cap_refusal(&request.with_return_max_bytes(134_217_729))
            else {
                panic!("expected a refusal for larger requests");
            };
            assert_eq!(code, "invalid_params");
            assert_eq!(
                detail,
                json!({"field": "return_max_bytes", "max_bytes": 134217728})
            );
        }
        assert!(manifest("motor")
            .capabilities
            .unwrap()
            .provides
            .contains(&RETURN_LARGE_CAPABILITY.into()));
    }
}

fn operator_reply(
    reply: Result<impl serde::Serialize, crate::motor::first::Refusal>,
) -> io::Result<HandlerOutcome> {
    match reply {
        Ok(reply) => response(reply),
        Err(refusal) => Ok(HandlerOutcome::Error {
            code: refusal.code.into(),
            message: refusal.message,
        }),
    }
}

pub(crate) fn response(value: impl serde::Serialize) -> io::Result<HandlerOutcome> {
    Ok(HandlerOutcome::Response(
        serde_json::to_vec(&value).map_err(io::Error::other)?,
    ))
}
pub(crate) const CANCEL_CHECKOUT_FORCE_FIELD: &str = "cancel_other_checkout_requires_force";

pub(crate) async fn direct_status_reply(
    motor: &Motor,
    id: uuid::Uuid,
    cancel_other_checkout_requires_force: bool,
) -> io::Result<HandlerOutcome> {
    let outcome = status_reply(motor, &json!({"job_id": id})).await?;
    let HandlerOutcome::Response(bytes) = outcome else {
        return Ok(outcome);
    };
    let mut value: Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if let Some(checkout) = motor.direct_checkout(id) {
        value["checkout"] = checkout.into();
    }
    if !cancel_other_checkout_requires_force {
        value[CANCEL_CHECKOUT_FORCE_FIELD] = false.into();
    }
    response(value)
}

pub(crate) async fn status_reply(
    motor: &Motor,
    params: &serde_json::Value,
) -> io::Result<HandlerOutcome> {
    let platform = optional_platform(params)?;
    if let Some(id) = params.get("job_id") {
        let id = serde_json::from_value(id.clone()).map_err(io::Error::other)?;
        let mut reply = motor.job_status(id).await?;
        if let Some(terminal) = &mut reply.terminal {
            motor.explain_cancel(id, terminal);
        }
        // Billing may have settled after the job's terminal record was
        // streamed; the status reply carries the figure as it stands now.
        let queue_wait_ms = reply
            .terminal
            .as_ref()
            .map(|terminal| terminal.queue_wait_ms);
        let hosted = motor.caller_hosted_state(id);
        let state = hosted.as_ref().map(|(state, _)| state);
        let hide_names = hosted.as_ref().is_some_and(|(_, hide)| *hide);
        let mut value = serde_json::to_value(crate::agent_route::status_with_hosted(
            reply, state, hide_names,
        ))
        .map_err(io::Error::other)?;
        if let Some(state) = state {
            if let Some(placement) = state.placement.as_ref() {
                value["placement"] = if hide_names {
                    crate::hosted::placement::FIRST_PARTY.into()
                } else {
                    crate::hosted::placement::terminal_placement(placement).into()
                };
            }
            if let Some(wait) = state.placement_wait_ms {
                value["placement_wait_ms"] = wait.into();
            }
        } else {
            if let Some(instance) = motor.direct_placement(id) {
                value["placement"] = instance.into();
            }
            value["placement_wait_ms"] = 0.into();
        }
        if let Some(wait) = queue_wait_ms {
            value["runner_queue_wait_ms"] = wait.into();
        }
        response(value)
    } else if !matches!(platform, None | Some(motor_protocol::Platform::Linux)) {
        let reply = motor.runner_status_for(platform.as_ref()).await?;
        if params.get("disk").and_then(serde_json::Value::as_bool) == Some(true) {
            response(reply)
        } else {
            response(reply.status)
        }
    } else if params.get("disk").and_then(serde_json::Value::as_bool) == Some(true) {
        response(motor.disk_status().await)
    } else {
        response(motor.status().await)
    }
}
fn optional_platform(params: &serde_json::Value) -> io::Result<Option<motor_protocol::Platform>> {
    params
        .get("platform")
        .filter(|value| !value.is_null())
        .map(|value| serde_json::from_value(value.clone()).map_err(io::Error::other))
        .transpose()
}
pub(crate) async fn reply(ctx: &RequestCtx, value: impl serde::Serialize) -> io::Result<()> {
    let body = serde_json::to_vec(&value).map_err(io::Error::other)?;
    tokio::select! {
        biased;
        _ = ctx.cancelled() => Err(io::Error::new(io::ErrorKind::NotConnected, "caller detached")),
        result = ctx.emit(body) => result.map_err(|error| match error {
            subc_client_rs::SubcModuleError::StaleRouteHandle(_)
            | subc_client_rs::SubcModuleError::WriterClosed => {
                io::Error::new(io::ErrorKind::NotConnected, error)
            }
            error => io::Error::other(error),
        }),
    }
}
/// Forward a job to an agent caller, whose resume cursor is `from_seq`.
async fn pump(ctx: &RequestCtx, stream: JobStream, from_seq: u64) -> io::Result<()> {
    crate::agent_route::pump(ctx, stream, from_seq).await
}

/// `pump` for a direct caller, writing each direct job's acceptance and
/// terminal outcome to ck-motor's log with `caller=direct`.
async fn pump_direct(ctx: &RequestCtx, stream: JobStream) -> io::Result<()> {
    pump_direct_secret(ctx, stream, None).await
}

pub(crate) fn direct_hosted_value(
    hosted: &crate::HostedJobState,
    hide_names: bool,
) -> serde_json::Result<Value> {
    serde_json::to_value(crate::hosted::placement::DirectHostedDisplay::new(
        hosted, hide_names,
    ))
}

/// `record` as a direct caller gets it, with what the CLI needs of its job. The
/// paths and the folder of its returned files come only with `first`, the first
/// record of a stream.
fn direct_record(
    job: Option<&crate::storage::Job>,
    mut record: StreamRecord,
    first: bool,
) -> serde_json::Result<Value> {
    if let StreamRecord::Terminal(terminal) = &mut record {
        crate::motor::cancel_any::explain(terminal, job);
    }
    let Some(job) = job else {
        return serde_json::to_value(record);
    };
    let hide_names = job.hides_hosted_names();
    let hosted = job.hosted_route_ref();
    if let (true, Some(hosted), StreamRecord::Terminal(terminal)) =
        (hide_names, hosted, &mut record)
    {
        crate::agent_route::redact_terminal(terminal, hosted);
    }
    let mut value = serde_json::to_value(record)?;
    if let Some(hosted) = hosted {
        value["hosted"] = direct_hosted_value(hosted, hide_names)?;
    }
    if let Some(result) = &job.return_result {
        value["return_result"] = serde_json::to_value(result)?;
    }
    if let Some(cap) = job.return_cap_bytes {
        value["return_cap_bytes"] = serde_json::json!(cap);
    }
    // Also an empty list: the CLI takes no names from anywhere else.
    if let Some(paths) = crate::motor::asked_files::of(job).filter(|_| first) {
        value["return_paths"] = serde_json::to_value(&paths)?;
        if let Some(workspace) = job.workspace_key.as_ref().filter(|_| !paths.is_empty()) {
            value["return_workspace"] = serde_json::json!(workspace);
        }
    }
    Ok(value)
}

#[cfg(test)]
mod attach_outcome_tests {
    use super::*;

    #[test]
    fn output_out_of_reach_has_a_code_of_its_own() {
        let text = "the job ended with exit code 3, but its output can't be fetched now";
        let unavailable = crate::motor::OutputUnavailable(text.into());
        assert!(matches!(
            attach_outcome(Err(io::Error::other(unavailable))),
            Ok(HandlerOutcome::Error { code, message })
                if code == OUTPUT_UNAVAILABLE && message == text
        ));
        assert!(attach_outcome(Err(io::Error::other(text))).is_err());
        assert!(matches!(
            attach_outcome(Ok(())),
            Ok(HandlerOutcome::Streamed)
        ));
    }
}

#[cfg(test)]
mod direct_record_tests {
    use super::*;
    use motor_protocol::{BytePayload, Outcome, Output, OutputStream, TerminalRecord};

    #[test]
    fn a_stored_terminal_does_not_travel_beside_an_output_record() {
        let id = Uuid::now_v7();
        let detail = "crates/generated/file.rs ".repeat(4_000);
        let mut terminal = TerminalRecord::new(id, Outcome::Exit { code: 1 }, 0, 0, 0);
        terminal.refusal_detail = Some(detail.clone());
        let mut job = crate::storage::Job {
            hosted: Some(crate::HostedJobState {
                placement: Some(motor_lease::Placement {
                    host: "test-host".into(),
                    vm: None,
                }),
                max_runtime_s: Some(60),
                terminal: Some(terminal),
                ..crate::HostedJobState::default()
            }),
            return_requested: Some(vec!["/work/artifact".into()]),
            workspace_key: Some("/work".into()),
            ..crate::storage::Job::default()
        };
        let output = |seq| {
            StreamRecord::Output(Output::new(
                seq,
                OutputStream::Stdout,
                BytePayload(b"line\n".to_vec()),
            ))
        };
        let first = direct_record(Some(&job), output(1), true).unwrap();
        assert!(first.to_string().len() < 1_000, "{first}");
        assert_eq!(first["hosted"]["placement"]["host"], "test-host");
        assert_eq!(first["hosted"]["max_runtime_s"], 60);
        assert_eq!(first["return_paths"], serde_json::json!(["/work/artifact"]));
        assert_eq!(first["return_workspace"], "/work");
        let second = direct_record(Some(&job), output(2), false).unwrap();
        assert!(second.get("return_paths").is_none(), "{second}");
        // The terminal record itself still carries its own detail.
        let terminal = job.hosted.as_mut().unwrap().terminal.take().unwrap();
        let last = direct_record(Some(&job), StreamRecord::Terminal(terminal), false).unwrap();
        assert_eq!(last["refusal_detail"], detail);
    }
}

async fn pump_direct_secret(
    ctx: &RequestCtx,
    stream: JobStream,
    mut secret: Option<crate::direct_secret::DirectSecret>,
) -> io::Result<()> {
    let id = stream.job_id;
    let storage = stream.storage();
    let mut terminal = false;
    let mut first = true;
    let result = forward(ctx.cancelled(), stream, |record| {
        match &record {
            StreamRecord::Accepted(_) => {
                tracing::info!(caller = "direct", job_id = %id, "direct job accepted")
            }
            StreamRecord::Terminal(t) => {
                terminal = true;
                tracing::info!(caller = "direct", job_id = %id, outcome = ?t.outcome,
                    killed = ?t.killed, "direct job terminal");
            }
            _ => {}
        }
        // Add the job's secret only to the live submission reply, after the
        // job records have left persistence. Replays must never disclose it
        // to another caller, including an agent that can attach to any job.
        let direct_job = secret
            .take()
            .map(|secret| serde_json::json!({"job_id": id, "secret": secret.expose()}));
        let value = direct_record(storage.job(id).as_ref(), record, std::mem::take(&mut first));
        async move {
            let mut value = value.map_err(io::Error::other)?;
            if let Some(direct_job) = direct_job {
                value["direct_job"] = direct_job;
            }
            reply(ctx, value).await
        }
    })
    .await;
    if !terminal {
        tracing::info!(caller = "direct", job_id = %id,
            "direct caller left before the terminal; the job runs until it ends or reaches its timeout");
    }
    result
}

/// Forward a job's records to its caller until the terminal record, or until the
/// request is cancelled. A cancelled request is a detach, never a job cancel:
/// the request is cancelled when the caller drops its stream (AFT does this on
/// Esc, a tool timeout or its own restart, then reattaches with exec.attach) and
/// when ck-motor itself shuts down. A hosted submission that has not sent Run
/// ends before start; an already submitted job continues unless exec.cancel stops it.
pub(crate) async fn forward<F, E>(
    cancelled: impl std::future::Future<Output = ()>,
    mut stream: JobStream,
    mut emit: E,
) -> io::Result<()>
where
    E: FnMut(StreamRecord) -> F,
    F: std::future::Future<Output = io::Result<()>>,
{
    tokio::pin!(cancelled);
    loop {
        tokio::select! {
            // A buffered record and route teardown can be ready together. Teardown
            // wins so the detached caller does not keep draining the job stream.
            biased;
            _ = &mut cancelled => {
                log_caller_detached(&stream);
                return Ok(());
            },
            record = stream.records.recv() => match record {
                Some(record) => {
                    let record = record?;
                    let terminal = matches!(record, StreamRecord::Terminal(_));
                    // Egress may be backpressured when the caller leaves. Keep
                    // observing cancellation while sending, not just while receiving.
                    let result = tokio::select! {
                        biased;
                        _ = &mut cancelled => {
                            log_caller_detached(&stream);
                            return Ok(());
                        }
                        result = emit(record) => result,
                    };
                    if let Err(error) = result {
                        if error.kind() == io::ErrorKind::NotConnected {
                            log_caller_detached(&stream);
                            return Ok(());
                        }
                        return Err(error);
                    }
                    if terminal {
                        stream.acknowledge_terminal()?;
                        return Ok(());
                    }
                },
                None => return Err(io::Error::other("stream ended without terminal record")),
            }
        }
    }
}

fn caller_detached_message(hosted: Option<&crate::HostedJobState>) -> &'static str {
    if hosted.is_some_and(|state| !state.run_sent()) {
        "submission ended before start; attach for the never-started outcome"
    } else {
        "job keeps running; attach to resume"
    }
}

fn log_caller_detached(stream: &JobStream) {
    eprintln!(
        "ck-motor: caller_detached job_id={} {}",
        stream.job_id,
        caller_detached_message(stream.hosted_state().as_ref())
    );
}

#[cfg(test)]
mod hosted_test_tests {
    use super::*;

    // Managed settings carry no broker_url, so production relies on the
    // default broker; --hosted and --boat-only must still be available there.
    #[test]
    fn hosted_runs_use_the_default_broker_when_no_broker_url_is_set() {
        let config = Config::default();
        assert!(config.broker_url.is_none());
        assert!(Handler::new(config.clone())
            .hosted_test_unavailable()
            .is_some());
        let handler =
            Handler::new(config).with_account_tokens(Arc::new(crate::AccountTokens::new(
                PathBuf::from("/nonexistent/connection.json"),
                "motor".into(),
            )));
        assert_eq!(handler.hosted_test_unavailable(), None);
    }

    #[test]
    fn the_fake_token_needs_an_explicit_broker_url() {
        let config = Config {
            broker_token_source: crate::config::BrokerTokenSource::Fake,
            runner_instance: "test".into(),
            ..Config::default()
        };
        let message = Handler::new(config.clone())
            .hosted_test_unavailable()
            .unwrap();
        assert!(message.contains("no broker_url configured"), "{message}");
        let configured = Config {
            broker_url: Some("http://127.0.0.1:9".into()),
            ..config
        };
        assert_eq!(Handler::new(configured).hosted_test_unavailable(), None);
    }
}

#[cfg(test)]
mod detach_tests {
    use super::*;

    #[test]
    fn hosted_detach_only_claims_running_after_run_was_sent() {
        let mut hosted = crate::HostedJobState::default();
        assert_eq!(
            caller_detached_message(Some(&hosted)),
            "submission ended before start; attach for the never-started outcome"
        );
        hosted.mark_run_sent();
        assert_eq!(
            caller_detached_message(Some(&hosted)),
            "job keeps running; attach to resume"
        );
        assert_eq!(
            caller_detached_message(None),
            "job keeps running; attach to resume"
        );
    }
}

#[cfg(test)]
mod health_tests {
    use super::*;
    use std::{
        future::Future,
        pin::Pin,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct CountingConnector(Arc<AtomicUsize>);
    impl crate::Connector for CountingConnector {
        fn connect(
            &self,
            _: Uuid,
        ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn crate::Duplex>>> + Send + '_>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(io::Error::other("offline")) })
        }
    }

    #[tokio::test]
    async fn health_hides_retained_host_leases_from_text_and_metrics() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-hosted-health");
        let calls = Arc::new(AtomicUsize::new(0));
        {
            let storage = crate::storage::Storage::open(&scratch).unwrap();
            for (host, code) in [
                ("ovh-2", None),
                ("other-host", None),
                ("ovh-2", Some("host_full")),
                ("boat:test", None),
            ] {
                storage
                    .hosted_route(
                        Uuid::now_v7(),
                        crate::HostedJobState {
                            placement: Some(motor_lease::Placement {
                                host: host.into(),
                                vm: Some("tenant".into()),
                            }),
                            lease_attempted: true,
                            hosted_code: code.map(str::to_owned),
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }
        }
        let motor = Motor::with_connector(
            Config::default(),
            &scratch,
            Arc::new(CountingConnector(calls.clone())),
        )
        .unwrap();
        let handler = Handler::new(Config::default()).with_motor(motor);
        let report = handler.health().await;
        let detail = report.detail.unwrap();
        let metrics = report.metrics.unwrap();
        let output = format!("{detail} {metrics}");
        for private in [
            "ovh-2",
            "other-host",
            "boat:test",
            "tenant",
            "host_full",
            "hosted_hosts",
            "slots",
        ] {
            assert!(!output.contains(private), "{output}");
        }
        assert!(metrics.get("hosted").is_none());
        assert!(detail.contains("CortexKit service running"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn health_check_reads_only_cache_without_runner_calls() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-health-cache");
        let calls = Arc::new(AtomicUsize::new(0));
        let mut motor = Motor::open(Config::default(), &scratch).unwrap();
        motor.set_connector(Arc::new(CountingConnector(calls.clone())));
        let handler = Handler::new(Config::default()).with_motor(motor);
        handler
            .health_cache
            .lock()
            .unwrap()
            .update(Some(true), tokio::time::Instant::now());
        {
            let mut cache = handler.health_cache.lock().unwrap();
            cache.account = Some(json!({"sign_in":"signed in", "broker":"ok"}));
            cache.jobs = Some(json!({"linux":{"waiting_for_capacity":1}}));
        }
        let mut health = Box::pin(handler.health());
        let std::task::Poll::Ready(report) = health
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
        else {
            panic!("cached health must return without waiting for I/O");
        };
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "health.check must never connect to the runner"
        );
        assert_eq!(report.status, HealthStatus::Ok);
        assert_eq!(
            report.metrics.unwrap()["platforms"]["linux"]["status"],
            "busy (queueing)"
        );
        assert!(report.detail.unwrap().contains("linux: busy"));
        handler.health_cache.lock().unwrap().account = None;
        handler.start_health_sampler();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while handler.health_cache.lock().unwrap().account.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        handler.shutdown().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "the background sampler must not probe direct Linux"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn health_sampler_keeps_the_account_result_for_five_minutes() {
        use crate::hosted::account::tests::{refusal, FakeVault};
        use std::time::Duration;
        use tokio::time::{sleep_until, Instant};

        let scratch = cortexkit_test_support::ScratchDir::new("motor-health-account-schedule");
        let config = Config::default();
        let motor = Motor::open(config.clone(), &scratch).unwrap();
        let vault = FakeVault::new(vec![Ok(refusal("auth_required")), Ok(refusal("transient"))]);
        let handler = Handler::new(config)
            .with_motor(motor)
            .with_account_tokens(vault.client());

        let start = Instant::now();
        handler.start_health_sampler();
        // Scripted vault refusals give distinguishable results without network I/O.
        for seconds in [1, 299] {
            sleep_until(start + Duration::from_secs(seconds)).await;
            assert_eq!(vault.requests.lock().unwrap().len(), 1, "at {seconds}s");
            let report = handler.health().await;
            assert_eq!(report.status, HealthStatus::Ok, "at {seconds}s");
            assert_eq!(
                report.summary.as_deref(),
                Some("Builds need a CortexKit account. Sign in with `ck account login`")
            );
            let metrics = report.metrics.unwrap();
            assert_eq!(
                metrics["connection"]["sign_in"],
                "not signed in; sign in with ck"
            );
            assert_eq!(metrics["machine"]["jobs"]["linux"]["running"], 0);
        }

        sleep_until(start + Duration::from_secs(301)).await;
        assert_eq!(vault.requests.lock().unwrap().len(), 2);
        let report = handler.health().await;
        assert_eq!(report.status, HealthStatus::Ok);
        // Not reaching the account service says nothing about the sign-in.
        let summary = report.summary.unwrap();
        assert!(
            summary.starts_with("The account service can't be reached"),
            "{summary}"
        );
        assert_eq!(
            report.metrics.unwrap()["connection"]["sign_in"],
            "not confirmed; Remote Builds will check again"
        );
        handler.shutdown().await;
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use std::{
        io::BufRead,
        process::{Command, Stdio},
        time::Duration,
    };

    #[cfg(unix)]
    #[test]
    fn unwritable_catalog_directory_warns_without_preventing_readiness() {
        use std::{fs, os::unix::fs::PermissionsExt};

        // The catalog writer runs on a blocking thread. Install the process-wide
        // log sink in a child so it doesn't affect other tests in this binary.
        const CHILD: &str = "MOTOR_TEST_UNWRITABLE_CATALOG";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "module::startup_tests::unwritable_catalog_directory_warns_without_preventing_readiness",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{stderr}"
            );
            return;
        }

        let scratch = cortexkit_test_support::ScratchDir::new("motor-startup-catalog");
        let data_dir = scratch.join("motor");
        let storage_root = data_dir.join("store.db.ck-motor");
        fs::create_dir_all(&storage_root).unwrap();
        // Block replacement even when the test process can bypass directory modes.
        fs::create_dir(data_dir.join("engram-catalog.json")).unwrap();
        let permissions = fs::metadata(&data_dir).unwrap().permissions();
        fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let logs = crate::logging::Captured::default();
        crate::logging::init_with_writer(logs.clone()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ready = runtime.block_on(async {
            let config = Config::default();
            let handler = Handler::new(config.clone()).with_engram_catalog();
            handler
                .initialize_storage(storage_root, Ok(data_dir.clone()), config)
                .await;
            let ready = handler.ready().await.is_ok();
            handler.shutdown().await;
            ready
        });
        drop(runtime);
        fs::set_permissions(&data_dir, permissions).unwrap();
        assert!(ready);
        let text = logs.text();
        assert!(
            text.lines().any(|line| {
                line.contains(" WARN ") && line.contains("could not write Engram backup catalog")
            }),
            "{text}"
        );
    }

    /// Windows has its own variables and always knows a folder for the user's
    /// data; see the test below.
    #[cfg(unix)]
    #[test]
    fn default_paths_require_an_absolute_data_home() {
        const EXPECTED: &str = "MOTOR_TEST_EXPECTED_DATA_HOME";
        if let Some(expected) = std::env::var_os(EXPECTED) {
            let roots = Config::default().worktree_roots;
            if expected.is_empty() {
                let error = module_data_dir("ck-motor").unwrap_err().to_string();
                assert!(error.contains("XDG_DATA_HOME nor HOME"), "{error}");
                assert!(roots.is_empty());
            } else {
                let expected = PathBuf::from(expected).join("cortexkit");
                for id in ["ck-motor", "motor"] {
                    assert_eq!(module_data_dir(id).unwrap(), expected.join(id));
                }
                assert_eq!(roots, [expected.join("alfonso/worktrees")]);
            }
            return;
        }

        for (xdg, home, expected) in [
            (Some("/test/data"), None, "/test/data"),
            (None, Some("/test/home"), "/test/home/.local/share"),
            (Some(""), Some("/test/home"), "/test/home/.local/share"),
            (
                Some("relative"),
                Some("/test/home"),
                "/test/home/.local/share",
            ),
            (Some("relative"), Some("relative"), ""),
            (None, None, ""),
        ] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "module::startup_tests::default_paths_require_an_absolute_data_home",
                ])
                .env(EXPECTED, expected);
            for (name, value) in [("XDG_DATA_HOME", xdg), ("HOME", home)] {
                match value {
                    Some(value) => child.env(name, value),
                    None => child.env_remove(name),
                };
            }
            let output = child.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "XDG_DATA_HOME={xdg:?}, HOME={home:?} ({})\n{stdout}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn default_paths_are_in_the_users_local_data() {
        const EXPECTED: &str = "MOTOR_TEST_EXPECTED_DATA";
        if let Some(expected) = std::env::var_os(EXPECTED) {
            let expected = PathBuf::from(expected);
            assert_eq!(module_data_dir("motor").unwrap(), expected.join("motor"));
            assert_eq!(
                Config::default().worktree_roots,
                [expected.join("alfonso/worktrees")]
            );
            return;
        }

        let scratch = cortexkit_test_support::ScratchDir::new("motor-data-home");
        let (local, roaming, xdg) = (
            scratch.join("local"),
            scratch.join("roaming"),
            scratch.join("xdg"),
        );
        let check = |xdg_value: Option<&std::path::Path>, expected: &std::path::Path| {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "module::startup_tests::default_paths_are_in_the_users_local_data",
                ])
                .env(EXPECTED, expected.join("cortexkit"))
                .env("LOCALAPPDATA", &local)
                .env("APPDATA", &roaming)
                .env_remove("XDG_DATA_HOME");
            if let Some(value) = xdg_value {
                child.env("XDG_DATA_HOME", value);
            }
            let output = child.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        check(None, &local);
        check(Some(&xdg), &xdg);
        check(Some(std::path::Path::new("relative")), &local);
        // An older installation kept its data in the roaming folder.
        std::fs::create_dir_all(roaming.join("cortexkit/run")).unwrap();
        check(None, &roaming);
    }

    #[test]
    fn storage_fallback_uses_the_runtime_module_data_directory() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-storage-fallback");
        let data_home = scratch.join("xdg-data");
        let ack = ModuleHelloAckBody {
            resume_token: None,
            negotiated_ver: subc_protocol::PROTOCOL_VERSION,
            subc_ops: Vec::new(),
            subc_capabilities: Vec::new(),
            storage: None,
            machine_id: None,
        };

        for module_id in ["ck-motor", "motor"] {
            let handler = Handler::new(Config::default()).with_module_id(module_id);
            let storage_root = handler
                .storage_root_with_data_dir(&ack, |id| Ok(data_home.join("cortexkit").join(id)))
                .unwrap();
            assert_eq!(
                storage_root,
                data_home
                    .join("cortexkit")
                    .join(module_id)
                    .join(&handler.config.runner_instance),
                "module id: {module_id}"
            );
        }
    }

    #[test]
    fn lease_holder_process() {
        let Some(root) = std::env::var_os("MOTOR_TEST_LEASE_ROOT") else {
            return;
        };
        let _storage = crate::storage::Storage::open(std::path::Path::new(&root)).unwrap();
        println!("LEASE HELD");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input).unwrap();
    }

    #[tokio::test]
    async fn startup_retries_a_live_process_lease_until_released() {
        let temp = cortexkit_test_support::ScratchDir::new("motor-startup-lease");
        let path = temp.join("module.sqlite");
        let root = PathBuf::from(format!("{}.ck-motor", path.display()));
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "module::startup_tests::lease_holder_process",
                "--nocapture",
            ])
            .env("MOTOR_TEST_LEASE_ROOT", &root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            assert!(output.read_line(&mut line).unwrap() > 0);
            if line.contains("LEASE HELD") {
                break;
            }
            line.clear();
        }
        let handler = Handler::new(Config::default());
        let descriptor = StorageDescriptor {
            module_id: "ck-motor".into(),
            storage_namespace: "ck-motor".into(),
            isolation: cortexkit_store_types::Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: path.to_string_lossy().into_owned(),
            },
        };
        let ack = ModuleHelloAckBody {
            resume_token: None,
            negotiated_ver: subc_protocol::PROTOCOL_VERSION,
            subc_ops: Vec::new(),
            subc_capabilities: Vec::new(),
            storage: Some(serde_json::to_value(descriptor).unwrap()),
            machine_id: None,
        };
        handler.on_hello_ack(&ack).await;
        // A busy lease is retried in the background, so the error becomes
        // visible only after the first attempt has run.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !handler
                .health()
                .await
                .detail
                .is_some_and(|detail| detail.contains("storage_lease_busy"))
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the first attempt reports the busy lease");
        assert!(handler.initialized().is_err());
        assert!(matches!(
            handler.health().await.status,
            HealthStatus::Failing
        ));
        // A request arriving now waits for the retry instead of failing.
        let waiting = tokio::spawn({
            let handler = handler.clone();
            async move { handler.ready().await.map(|_| ()).map_err(|e| e.to_string()) }
        });
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the waiting request is answered once the lease is free")
            .unwrap()
            .expect("startup recovers without another hello acknowledgement");
        handler.shutdown().await;
    }

    #[tokio::test]
    async fn invalid_descriptor_leaves_startup_unavailable_without_panicking() {
        let handler = Handler::new(Config::default());
        let ack = ModuleHelloAckBody {
            resume_token: None,
            negotiated_ver: subc_protocol::PROTOCOL_VERSION,
            subc_ops: Vec::new(),
            subc_capabilities: Vec::new(),
            storage: Some(json!({"backend": "invalid"})),
            machine_id: None,
        };
        handler.on_hello_ack(&ack).await;
        assert!(handler
            .initialized()
            .err()
            .unwrap()
            .to_string()
            .contains("invalid_storage_descriptor"));
        assert!(matches!(
            handler.health().await.status,
            HealthStatus::Failing
        ));
        assert!(handler.startup_task.lock().unwrap().is_none());
        // Startup has failed for good, so a request is refused at once rather
        // than after the storage deadline.
        let refusal = tokio::time::timeout(Duration::from_secs(1), handler.ready())
            .await
            .expect("a failed startup refuses without waiting")
            .err()
            .unwrap();
        assert_eq!(refusal.kind(), io::ErrorKind::NotConnected);
        assert!(refusal.to_string().contains("invalid_storage_descriptor"));
    }
}

#[cfg(test)]
mod pool_classifier_tests {
    use super::*;

    #[test]
    fn canonical_agent_and_direct_stream_envelopes_use_long_held_pool() {
        for key in ["op", "method"] {
            for op in ["exec.run", "exec.attach"] {
                for secret in [None, Some("a".repeat(64))] {
                    let mut envelope =
                        json!({key:op, "params":{"command":"payload"}, "preset":"dev"});
                    if let Some(secret) = secret {
                        envelope["direct_secret"] = json!(secret);
                    }
                    let body = serde_json::to_vec(&envelope).unwrap();
                    let class = request_class(&body);
                    assert_eq!(
                        class.pool,
                        RequestPool::LongHeld,
                        "{}",
                        String::from_utf8_lossy(&body)
                    );
                    assert_eq!(class.op, Some(op));
                }
            }
        }
        for op in [
            "exec.status",
            "exec.cancel",
            "runner.health",
            "exec.runner",
            "exec.runaway",
        ] {
            let body = serde_json::to_vec(&json!({"op":op,"params":{"op":"exec.run"}})).unwrap();
            assert_eq!(request_class(&body).pool, RequestPool::Default);
        }
        // The reader inspects only the envelope head, even with an invalid or
        // enormous payload. Deserialization remains the handler's job.
        assert_eq!(
            request_class(br#"{"op":"exec.run","params":invalid"#).pool,
            RequestPool::LongHeld
        );
        assert_eq!(
            request_class(&vec![b'x'; 1024 * 1024]).pool,
            RequestPool::Default
        );
    }

    #[test]
    fn aft_method_envelopes_and_keyed_resubmits_use_long_held_pool() {
        let run = serde_json::to_vec(&json!({"method":"exec.run", "params":{
            "submission_key":"caller:submission-0001", "resume_from_seq":7,
            "command":"echo hello"
        }}))
        .unwrap();
        let attach = serde_json::to_vec(&json!({"method":"exec.attach", "params":{
            "job_id":"00000000-0000-0000-0000-000000000001", "from_seq":0
        }}))
        .unwrap();
        assert!(run.starts_with(br#"{"method":"exec.run","params":{"#));
        assert!(attach.starts_with(br#"{"method":"exec.attach","params":{"#));
        assert_eq!(request_class(&run).pool, RequestPool::LongHeld);
        assert_eq!(request_class(&attach).pool, RequestPool::LongHeld);
        for body in [
            br#"{"method":"exec.run_x","params":{}}"#.as_slice(),
            br#"{"op":"exec.attachment","params":{}}"#.as_slice(),
            br#"{"method":"exec.run"x}"#.as_slice(),
        ] {
            assert_eq!(request_class(body).pool, RequestPool::Default);
        }
        assert_eq!(
            request_class(br#"{"method":"exec.run"}"#).pool,
            RequestPool::LongHeld
        );
    }

    #[test]
    fn fallback_counter_counts_every_dispatch_but_warns_once_per_minute() {
        let logs = crate::logging::Captured::default();
        let _guard = crate::logging::scoped(logs.clone());
        let fallbacks = PoolFallbacks::default();
        let now = std::time::Instant::now();
        fallbacks.record("exec.run", br#"{"params":{},"method":"exec.run"}"#, now);
        fallbacks.record(
            "exec.attach",
            br#"{"params":{},"method":"exec.attach"}"#,
            now + std::time::Duration::from_secs(10),
        );
        assert_eq!(fallbacks.total.load(Ordering::Relaxed), 2);
        let first = logs.text();
        assert_eq!(
            first.matches("long-held request used default pool").count(),
            1
        );
        assert!(
            first.contains("WARN")
                && first.contains("op=exec.run")
                && first.contains("first_key=\"params\""),
            "{first}"
        );
        fallbacks.record(
            "exec.attach",
            br#"{ "preset":"dev","method":"exec.attach"}"#,
            now + std::time::Duration::from_secs(60),
        );
        let reopened = logs.text();
        assert_eq!(fallbacks.total.load(Ordering::Relaxed), 3);
        assert_eq!(
            reopened
                .matches("long-held request used default pool")
                .count(),
            2
        );
        assert!(
            reopened.contains("op=exec.attach") && reopened.contains("first_key=\"preset\""),
            "{reopened}"
        );
        assert_eq!(
            first_envelope_key(b" \n { \"params\":{},\"method\":\"exec.run\"}"),
            "params"
        );
        assert_eq!(first_envelope_key(&vec![b' '; 512]), "<unavailable>");
    }
}
