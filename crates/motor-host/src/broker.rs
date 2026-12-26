//! One sender orders all signed host requests under one durable counter.
use crate::{
    billing::{sign_request, Request},
    server::{unix_ms, Runtime},
};
use anyhow::Result;
use ed25519_dalek::SigningKey;
use motor_lease::Heartbeat;
use serde_json::Value;
use std::{sync::Arc, time::Duration};

/// An explicit operator configuration can redirect broker transport, not token
/// identity. Never expose fake-broker admission on a public listener.
pub fn fake_broker_endpoint(url: &str, listen: &str) -> Result<String> {
    let parsed = reqwest::Url::parse(url)?;
    anyhow::ensure!(
        parsed.scheme() == "http"
            && matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]"))
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.path() == "/"
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "fake broker must be an http loopback origin"
    );
    let listen: std::net::SocketAddr = listen.parse()?;
    anyhow::ensure!(
        listen.ip().is_loopback(),
        "fake broker requires loopback listen"
    );
    Ok(parsed.as_str().trim_end_matches('/').into())
}

#[cfg(unix)]
pub fn trusted_override_config(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    anyhow::ensure!(path.is_absolute(), "override config must be absolute");
    for ancestor in path.ancestors() {
        let metadata = std::fs::symlink_metadata(ancestor)?;
        anyhow::ensure!(
            !metadata.file_type().is_symlink()
                && metadata.uid() == 0
                && metadata.mode() & 0o022 == 0,
            "override config and ancestors must be root-owned and not writable by others"
        );
    }
    Ok(())
}

pub struct Sender {
    runtime: Arc<Runtime>,
    key: SigningKey,
    client: reqwest::blocking::Client,
    endpoint: String,
    last_closed_subjects: std::collections::BTreeSet<String>,
    /// Whether the last accepted heartbeat reported a reservation, so the
    /// log shows when a reservation starts and ends.
    reservation_reported: bool,
    /// After a failed heartbeat every request waits.
    retry: Retry,
    /// After a failed usage report only the next report waits: the broker
    /// places no jobs on a host whose heartbeats stop.
    usage_retry: Retry,
    /// Whether a waiting usage report goes before a waiting heartbeat. They
    /// take turns, so that neither can hold the other back.
    usage_turn: bool,
    metrics: Option<std::sync::mpsc::Receiver<Request>>,
    #[cfg(test)]
    heartbeats: Heartbeats,
    #[cfg(test)]
    pub(crate) signing_clock: Option<Box<dyn Fn() -> u64 + Send + Sync>>,
}

/// The heartbeat interval. After a failure the sender waits at least this
/// long, doubling up to `MAX_RETRY_MS`, so a broker that keeps refusing a
/// request never sees a tight retry loop.
const RETRY_MS: u64 = 15_000;
const MAX_RETRY_MS: u64 = 120_000;

#[derive(Default)]
struct Retry {
    /// Consecutive failed attempts, which set how long the next one waits.
    failures: u32,
    /// No attempt is made before this time after a failure.
    at_ms: u64,
}
impl Retry {
    fn failed(&mut self, now_ms: u64) {
        self.failures = self.failures.saturating_add(1);
        self.at_ms = now_ms.saturating_add(retry_delay_ms(self.failures));
    }
}

fn retry_delay_ms(failures: u32) -> u64 {
    RETRY_MS
        .saturating_mul(1 << failures.saturating_sub(1).min(8))
        .min(MAX_RETRY_MS)
}

/// Names an outbox entry in logs by its route and job, never its body.
fn kind(request: &Request) -> &'static str {
    if request.path.ends_with("/usage") {
        "usage"
    } else if request.path.ends_with("/heartbeat") {
        "heartbeat"
    } else {
        "other"
    }
}
impl Sender {
    #[cfg(test)]
    pub fn test_metrics(&mut self) -> std::sync::mpsc::SyncSender<Request> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.metrics = Some(rx);
        tx
    }
    #[cfg(test)]
    pub fn test_endpoint(&mut self, endpoint: String) {
        self.endpoint = endpoint;
    }
    pub fn new(runtime: Arc<Runtime>, key: SigningKey) -> Result<Self> {
        Ok(Self {
            #[cfg(test)]
            heartbeats: Heartbeats::new(runtime.clone()),
            #[cfg(test)]
            signing_clock: None,
            endpoint: runtime.broker_endpoint.clone(),
            runtime,
            key,
            client: crate::tls::http_client_builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            last_closed_subjects: Default::default(),
            reservation_reported: false,
            retry: Retry::default(),
            usage_retry: Retry::default(),
            usage_turn: false,
            metrics: None,
        })
    }
    #[cfg(test)]
    pub fn step(&mut self, now_ms: u64) -> Result<()> {
        self.heartbeats.step(now_ms)?;
        self.send_next(now_ms)
    }
    fn signing_time(&self) -> u64 {
        #[cfg(test)]
        if let Some(clock) = &self.signing_clock {
            return clock();
        }
        unix_ms()
    }
    /// The queued request to send now. A failed one stays queued unchanged; a
    /// newer heartbeat replaces an unsent one, whose state is out of date.
    fn next_request(&self, outbox: &[Request], now_ms: u64) -> Option<Request> {
        let heartbeat = outbox.iter().find(|r| r.job.is_none());
        let usage = outbox
            .iter()
            .find(|r| r.job.is_some())
            .filter(|_| now_ms >= self.usage_retry.at_ms);
        if self.usage_turn {
            usage.or(heartbeat).cloned()
        } else {
            heartbeat.or(usage).cloned()
        }
    }
    fn retry_for(&mut self, request: &Request) -> &mut Retry {
        if request.job.is_some() {
            &mut self.usage_retry
        } else {
            &mut self.retry
        }
    }
    pub fn send_next(&mut self, now_ms: u64) -> Result<()> {
        // Drain even during backoff: diagnostics must never build an outbox
        // behind the heartbeat and settlement traffic needed for placement.
        let metrics = self.metrics.as_ref().and_then(|r| r.try_recv().ok());
        if now_ms < self.retry.at_ms {
            return Ok(());
        }
        let request = {
            let mut host = self.runtime.host.lock().expect("host lock");
            host.expire_outbox(now_ms)?;
            let request = self.next_request(&host.snapshot.outbox, now_ms);
            if let Some(request) = &request {
                if let Some(check) = crate::wire::request_violation(&request.path, &request.body) {
                    tracing::error!(
                        request = kind(request),
                        job_id = request.job,
                        check,
                        "host_request_invalid"
                    );
                    host.reject_request(request)?;
                    return Ok(());
                }
            }
            request
        };
        let Some(request) = request else {
            if let Some(metrics) = metrics {
                self.send_metrics(metrics, now_ms)?;
            }
            return Ok(());
        };
        self.usage_turn = request.job.is_none();
        // The reservation flag and free capacity actually signed into this
        // heartbeat, logged once the broker accepts it.
        let mut reported = None;
        let (headers, body) = {
            let mut host = self.runtime.host.lock().expect("host lock");
            // Erasure describes current state, not the queued heartbeat's age.
            // Add it only to the signed bytes, so retries recheck holdings and
            // a heartbeat restored from the outbox cannot confirm after restart.
            let mut sent = request.clone();
            if request.path.ends_with("/heartbeat") {
                let mut heartbeat: Heartbeat = serde_json::from_slice(&request.body)?;
                let gone = host.closed_gone(&self.last_closed_subjects);
                // A persisted heartbeat can outlive the hold or an enabled setting.
                // Only clear the flag here; the queued capacity reflects the old status.
                let reservation_active = heartbeat.reservation_active && host.reservation_active();
                if heartbeat.closed_gone != gone
                    || heartbeat.reservation_active != reservation_active
                {
                    heartbeat.closed_gone = gone;
                    heartbeat.reservation_active = reservation_active;
                    // The broker refuses an end without its reservation.
                    heartbeat.reservation_until_ms = heartbeat
                        .reservation_until_ms
                        .filter(|_| reservation_active);
                    sent.body = serde_json::to_vec(&heartbeat)?;
                }
                reported = Some((
                    heartbeat.reservation_active,
                    heartbeat.free_vcpus,
                    heartbeat.free_mem_mib,
                ));
            }
            // Waiting for the host lock can outlast the broker's timestamp window.
            let headers = sign_request(
                &mut host,
                &self.runtime.host_id,
                &sent,
                self.signing_time(),
                &self.key,
            )?;
            (headers, sent.body)
        };
        let response = self
            .client
            .post(format!("{}{}", self.endpoint, request.path))
            .header("CK-Host", headers.host)
            .header("CK-Timestamp", headers.timestamp.to_string())
            .header("CK-Counter", headers.counter.to_string())
            .header("CK-Signature", headers.signature)
            .header("Content-Type", "application/json")
            .body(body)
            .send();
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                self.retry_for(&request).failed(now_ms);
                return Err(error.into());
            }
        };
        let status = response.status().as_u16();
        let bytes = response.bytes().unwrap_or_default();
        let mut body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if (200..300).contains(&status)
            && request.path.ends_with("/heartbeat")
            && body.get("revoked").is_some()
        {
            if let Err(error) = motor_lease::heartbeat_revocations(&bytes) {
                // Validate raw JSON before Value can discard duplicate object members.
                tracing::warn!(reason = %error, "host_heartbeat_revocations_invalid");
                body.as_object_mut()
                    .expect("revoked member belongs to an object")
                    .remove("revoked");
            }
        }
        // CLOUD's error bodies are exactly {"error":"<code>"}; the code is the
        // only part of a reply worth logging.
        let code = body["error"].as_str().unwrap_or("");
        if status == 401 {
            tracing::error!("host_auth_failed_retire_key_if_clock_reversed");
        }
        if status == 400 {
            // The broker refused this body's shape. Resending it cannot
            // succeed, so set it aside and move on to the next request.
            tracing::error!(
                request = kind(&request),
                job_id = request.job,
                status,
                code,
                "host_request_rejected"
            );
            self.runtime
                .host
                .lock()
                .expect("host lock")
                .reject_request(&request)?;
            self.retry_for(&request).failed(now_ms);
            return Ok(());
        }
        if self
            .runtime
            .host
            .lock()
            .expect("host lock")
            .finish_request(&request, status, &body)?
        {
            if request.path.ends_with("/heartbeat") && (200..300).contains(&status) {
                if let Some(draining) = heartbeat_draining(&body) {
                    let mut host = self.runtime.host.lock().expect("host lock");
                    host.broker_draining = draining;
                    // Timestamp receipt, not send time: an update must wait for
                    // the broker's acknowledgement after the drain was set.
                    host.broker_heartbeat_at_ms = Some(crate::server::unix_ms());
                }
                if let Some((active, free_vcpus, free_mem_mib)) = reported {
                    // Only a macOS host holding a reservation sets the flag, so
                    // other hosts never log this.
                    if active || self.reservation_reported {
                        tracing::info!(
                            reservation_active = active,
                            free_vcpus,
                            free_mem_mib,
                            "host_reservation_reported"
                        );
                    }
                    self.reservation_reported = active;
                }
                self.closed_accounts(&body, now_ms);
            }
            *self.retry_for(&request) = Retry::default();
        } else {
            let retry = self.retry_for(&request);
            retry.failed(now_ms);
            let retry_in_ms = retry.at_ms.saturating_sub(now_ms);
            tracing::warn!(
                request = kind(&request),
                job_id = request.job,
                status,
                code,
                retry_in_ms,
                "host_request_unconfirmed"
            );
        }
        Ok(())
    }
    fn send_metrics(&self, request: Request, now_ms: u64) -> Result<()> {
        if now_ms.saturating_sub(request.created_ms) >= 60_000 {
            return Ok(());
        }
        let headers = {
            let mut host = self.runtime.host.lock().expect("host lock");
            // Recheck after collection: an admission can publish a heartbeat
            // while the sampler is running. A refused usage report that waits
            // for its next attempt can stay queued for days and does not count.
            if self.next_request(&host.snapshot.outbox, now_ms).is_some() {
                return Ok(());
            }
            sign_request(
                &mut host,
                &self.runtime.host_id,
                &request,
                self.signing_time(),
                &self.key,
            )?
        };
        let response = self
            .client
            .post(format!("{}{}", self.endpoint, request.path))
            .timeout(METRICS_TIMEOUT)
            .header("CK-Host", headers.host)
            .header("CK-Timestamp", headers.timestamp.to_string())
            .header("CK-Counter", headers.counter.to_string())
            .header("CK-Signature", headers.signature)
            .header("Content-Type", "application/json")
            .body(request.body)
            .send();
        match response {
            Ok(response) => {
                let status = response.status().as_u16();
                let mut body = Vec::new();
                use std::io::Read;
                let _ = response.take(512).read_to_end(&mut body);
                let reply = motor_lease::metrics::parse_reply(status, &body);
                // A timed-out metrics request can arrive after a heartbeat
                // used a higher counter. The broker rejects only the old
                // sample; the heartbeat and its host state remain valid.
                match reply {
                    motor_lease::metrics::MetricsReply::Accepted => {}
                    motor_lease::metrics::MetricsReply::AuthFailed => {
                        tracing::debug!(status, "host_metrics_dropped")
                    }
                    motor_lease::metrics::MetricsReply::BadRequest { field } => {
                        tracing::warn!(status, field, "host_metrics_dropped")
                    }
                    _ => tracing::warn!(status, "host_metrics_dropped"),
                }
            }
            Err(_) => tracing::warn!("host_metrics_push_failed"),
        }
        Ok(())
    }
    /// Records the closed accounts a heartbeat reply lists. The heartbeat
    /// already succeeded: a journal failure here is logged, and the broker
    /// lists the same subjects again in its next reply.
    fn closed_accounts(&mut self, reply: &Value, now_ms: u64) {
        let subjects = crate::closure::closed_subjects(reply);
        self.last_closed_subjects.clear();
        if !subjects.is_empty() {
            let result = self
                .runtime
                .host
                .lock()
                .expect("host lock")
                .close_subjects(&subjects, now_ms);
            match result {
                Ok(_) => self.last_closed_subjects.extend(subjects),
                Err(error) => tracing::error!(%error, "closed_accounts_not_recorded"),
            }
        }
    }
}

fn heartbeat_draining(reply: &Value) -> Option<bool> {
    // A malformed success body is not evidence that placement has stopped.
    for field in ["ignored", "closed_subjects"] {
        if !reply[field].as_array()?.iter().all(Value::is_string) {
            return None;
        }
    }
    match reply.get("draining") {
        Some(value) => value.as_bool(),
        None => Some(false),
    }
}

fn lifecycle_state(mut heartbeat: Heartbeat) -> Heartbeat {
    // Elapsed time and free RAM change continuously, not lifecycle state.
    heartbeat.free_mem_mib = 0;
    for job in &mut heartbeat.running {
        job.elapsed_ms = 0;
    }
    heartbeat
}

const METRICS_TIMEOUT: Duration = Duration::from_secs(3);

pub fn run(runtime: Arc<Runtime>, key: SigningKey, storage: std::path::PathBuf) -> Result<()> {
    run_sender(runtime, key, storage, None)
}

pub type Flush = (std::time::Instant, tokio::sync::oneshot::Sender<Result<()>>);

#[cfg(windows)]
pub fn run_service(
    runtime: Arc<Runtime>,
    key: SigningKey,
    storage: std::path::PathBuf,
    flush: std::sync::mpsc::Receiver<Flush>,
) -> Result<()> {
    run_sender(runtime, key, storage, Some(flush))
}

fn start_metrics_sampler(
    sampler_runtime: Arc<Runtime>,
    storage: std::path::PathBuf,
) -> std::sync::mpsc::Receiver<Request> {
    let (metrics_tx, metrics_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut sampler = crate::metrics::Sampler::default();
        // Prime CPU counters so busy_pct describes an interval, not uptime.
        let _ = sampler.sample(&sampler_runtime, &storage, unix_ms());
        // Offset the minute timer from heartbeat boundaries: otherwise an idle
        // host could drop every sample behind the heartbeat due at that instant.
        let mut next = std::time::Instant::now() + Duration::from_millis(RETRY_MS / 2);
        loop {
            std::thread::sleep(next.saturating_duration_since(std::time::Instant::now()));
            next = std::time::Instant::now() + Duration::from_secs(60);
            let result = sampler
                .sample(&sampler_runtime, &storage, unix_ms())
                .and_then(|sample| {
                    let body = sample.encode(unix_ms()).map_err(anyhow::Error::msg)?;
                    Ok(Request {
                        path: format!("/v1/hosts/{}/metrics", sampler_runtime.host_id),
                        body,
                        job: None,
                        created_ms: sample.at_ms,
                    })
                });
            match result {
                Ok(request) => {
                    // The sender takes a sample only after pending heartbeats
                    // and usage reports, so a busy host can still hold the
                    // previous minute's sample. Say so: otherwise the gap
                    // shows only as missing rows on the broker's side.
                    if let Err(std::sync::mpsc::TrySendError::Full(_)) =
                        metrics_tx.try_send(request)
                    {
                        tracing::info!("host_metrics_sample_skipped");
                    }
                }
                Err(_) => tracing::warn!("host_metrics_sample_failed"),
            }
        }
    });
    metrics_rx
}

fn run_sender(
    runtime: Arc<Runtime>,
    key: SigningKey,
    storage: std::path::PathBuf,
    flush: Option<std::sync::mpsc::Receiver<Flush>>,
) -> Result<()> {
    let mut heartbeats = Heartbeats::new(runtime.clone());
    // Publishing cannot wait for an in-flight broker response: admission changes
    // and observation timestamps must reach the durable queue during an outage.
    std::thread::spawn(move || loop {
        if heartbeats.step(unix_ms()).is_err() {
            tracing::warn!("heartbeat_publish_failed");
        }
        std::thread::sleep(Duration::from_millis(250));
    });
    let metrics = crate::metrics::start_on(std::env::consts::OS, || {
        start_metrics_sampler(runtime.clone(), storage)
    });
    let mut sender = Sender::new(runtime, key)?;
    sender.metrics = metrics;
    loop {
        if sender.send_next(unix_ms()).is_err() {
            tracing::warn!("host_request_retry");
        }
        if let Some(flush) = &flush {
            match flush.recv_timeout(Duration::from_millis(250)) {
                Ok((deadline, reply)) => {
                    // This is the only sender allowed to advance the durable
                    // counter. Retry once immediately; leave unsent usage in
                    // SQLite if the broker is unreachable during shutdown.
                    sender.retry.at_ms = 0;
                    sender.usage_retry.at_ms = 0;
                    let _ = reply.send(sender.flush(deadline));
                    return Ok(());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        } else {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

impl Sender {
    fn flush(&mut self, deadline: std::time::Instant) -> Result<()> {
        loop {
            let pending = !self
                .runtime
                .host
                .lock()
                .expect("host lock")
                .snapshot
                .outbox
                .is_empty();
            if !pending {
                return Ok(());
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "host outbox flush timed out"
            );
            self.send_next(unix_ms())?;
            anyhow::ensure!(
                self.retry.at_ms.max(self.usage_retry.at_ms) <= unix_ms(),
                "broker did not accept host outbox during stop"
            );
        }
    }
}

pub struct Heartbeats {
    runtime: Arc<Runtime>,
    last_heartbeat: u64,
    last_state: Option<Heartbeat>,
    last_queued_memory: Option<u64>,
}
impl Heartbeats {
    pub fn new(runtime: Arc<Runtime>) -> Self {
        Self {
            runtime,
            last_heartbeat: 0,
            last_state: None,
            last_queued_memory: None,
        }
    }
    pub fn step(&mut self, now_ms: u64) -> Result<()> {
        let (tenants, local): (Vec<_>, _) = {
            let host = self.runtime.host.lock().expect("host lock");
            let local = host.settings.local_runner().is_some();
            let tenants =
                if local || matches!(&host.settings, crate::config::HostSettings::PerJob(_)) {
                    Vec::new()
                } else {
                    host.tenants.values().map(|t| t.tenant.clone()).collect()
                };
            (tenants, local)
        };
        let mut healthy = self.last_state.as_ref().is_none_or(|h| h.healthy);
        let due = now_ms.saturating_sub(self.last_heartbeat) >= 15_000;
        // A failed probe latches the storage refusal; the heartbeat is still
        // sent, advertising no free vCPUs.
        self.runtime.probe_storage_at(now_ms);
        let changed = {
            let host = self.runtime.host.lock().expect("host lock");
            // Free memory is not lifecycle state, so any value compares equal.
            self.last_state.as_ref()
                != Some(&lifecycle_state(
                    host.heartbeat_unlogged(now_ms, 0, healthy),
                ))
        };
        if due || changed {
            if local {
                self.runtime.sample_local_runner();
            }
            let previous_health = healthy;
            healthy = true;
            // The memory probe below needs the list again.
            for tenant in tenants.clone() {
                // Snapshot I/O can exceed an ordinary helper RPC deadline.
                // Publish lifecycle state without queueing a stale adopt behind
                // the same tenant's suspend/wake/administrative operation.
                let operations = self.runtime.tenant_operations(&tenant)?;
                let _operation = match operations.try_lock() {
                    Ok(operation) => operation,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        healthy &= previous_health;
                        continue;
                    }
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        anyhow::bail!("tenant operations lock poisoned")
                    }
                };
                let ready = {
                    let host = self.runtime.host.lock().expect("host lock");
                    if host.is_suspending(&tenant) {
                        healthy &= previous_health;
                        continue;
                    }
                    host.is_ready(&tenant)
                };
                match self.runtime.control.adopt(&tenant) {
                    Ok(false) if ready => self
                        .runtime
                        .host
                        .lock()
                        .expect("host lock")
                        .lose_tenant(&tenant, now_ms)?,
                    Ok(true) if ready => match self.runtime.control.metrics(&tenant) {
                        Ok(sample) => self
                            .runtime
                            .host
                            .lock()
                            .expect("host lock")
                            .sample(&tenant, sample)?,
                        Err(_) => {
                            healthy = false;
                            tracing::warn!(tenant, "usage_metrics_unavailable");
                        }
                    },
                    Err(_) => healthy = false,
                    _ => {}
                }
            }
        }
        if !local && (due || changed) {
            self.runtime.host.lock().expect("host lock").clear_warm();
        }
        self.probe_memory(&tenants, now_ms, due || changed)?;
        let mut host = self.runtime.host.lock().expect("host lock");
        let per_job = matches!(host.settings, crate::config::HostSettings::PerJob(_));
        let memory = if local {
            0 // The local runner's snapshot supplies both capacity figures.
        } else if per_job {
            host.job_placeable_mem_mib(now_ms)
        } else {
            host.free_mem_mib(now_ms)
        };
        let heartbeat = host.heartbeat(now_ms, memory, healthy);
        // A memory refusal can mean the broker is still placing against an
        // older sample. Skip the refresh if we've already queued a low enough one.
        let memory_stale = per_job
            && host.job_memory_refused
            && self
                .last_queued_memory
                .is_none_or(|last| heartbeat.free_mem_mib < last);
        let state = lifecycle_state(heartbeat.clone());
        // A lease can change while this step runs. In local-runner mode wait
        // for the next step so every published heartbeat has a fresh admin read.
        if (!local || due || changed)
            && (due || memory_stale || self.last_state.as_ref() != Some(&state))
        {
            // A body the broker would refuse with 400 is never queued. It is
            // checked again at the next interval or state change.
            if let Some(check) = crate::wire::heartbeat_violation(&heartbeat) {
                tracing::error!(check, "heartbeat_invalid");
            } else {
                host.queue_heartbeat(&self.runtime.host_id, &heartbeat, now_ms)?;
                self.last_queued_memory = Some(heartbeat.free_mem_mib);
            }
            self.last_heartbeat = now_ms;
            self.last_state = Some(state);
        }
        host.job_memory_refused = false;
        Ok(())
    }
}
impl Heartbeats {
    /// Asks each running tenant's runner for its guest's memory and disk report
    /// when its last sample is due for renewal. A tenant busy with a wake,
    /// suspend or other operation is skipped; its sample ages, and a sample
    /// older than the freshness bound advertises no free memory.
    fn probe_memory(&self, tenants: &[String], now_ms: u64, heartbeat: bool) -> Result<()> {
        for tenant in tenants {
            if !self
                .runtime
                .host
                .lock()
                .expect("host lock")
                .memory_probe_due(tenant, now_ms, heartbeat)
            {
                continue;
            }
            let operations = self.runtime.tenant_operations(tenant)?;
            let _operation = match operations.try_lock() {
                Ok(operation) => operation,
                Err(std::sync::TryLockError::WouldBlock) => continue,
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    anyhow::bail!("tenant operations lock poisoned")
                }
            };
            if !self
                .runtime
                .host
                .lock()
                .expect("host lock")
                .memory_probe_due(tenant, now_ms, heartbeat)
            {
                continue;
            }
            let sample = self
                .runtime
                .control
                .runner_sample(tenant)
                .map_err(|error| format!("{error:#}"));
            // Reuse the status probe's disk report and the metrics clamp;
            // heartbeat placement must not trust a guest's disk size.
            let disk = sample.as_ref().ok().and_then(|sample| {
                let disk = sample.guest_disk.as_ref()?;
                let quota = self.runtime.control.disk_quota_bytes(tenant).ok()?;
                let (free, total) = crate::metrics::clamp_guest_disk(disk, quota)?;
                Some((disk.age_ms, free, total))
            });
            let mut host = self.runtime.host.lock().expect("host lock");
            if let Some((age_ms, free, total)) = disk {
                host.record_disk(tenant, now_ms, age_ms, free, total);
            }
            host.record_memory(
                tenant,
                now_ms,
                sample
                    .as_ref()
                    .map(|s| s.mem_available_bytes)
                    .map_err(Clone::clone),
            );
            // A failed probe leaves the previous fill sample to go stale, so
            // it stops counting rather than lingering.
            if let Ok(sample) = sample {
                host.record_fill(tenant, now_ms, sample.fill_permits);
                if heartbeat {
                    host.record_warm(tenant, now_ms, sample.held_workspaces);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod qualification_tests {
    use super::*;
    #[test]
    fn fake_broker_override_refuses_nonloopback_origins() {
        for url in [
            "http://example.com",
            "https://127.0.0.1",
            "http://127.0.0.2",
            "http://localhost",
            "http://127.0.0.1/x",
            "http://127.0.0.1?x",
            "http://u@127.0.0.1",
        ] {
            assert!(
                fake_broker_endpoint(url, "127.0.0.1:1234").is_err(),
                "{url}"
            );
        }
        assert_eq!(
            fake_broker_endpoint("http://127.0.0.1:1234", "127.0.0.1:4321").unwrap(),
            "http://127.0.0.1:1234"
        );
        assert_eq!(
            fake_broker_endpoint("http://[::1]:1234", "[::1]:4321").unwrap(),
            "http://[::1]:1234"
        );
    }
    #[test]
    fn fake_broker_override_refuses_public_listen() {
        for listen in ["0.0.0.0:1234", "[::]:1234", "192.0.2.1:1234"] {
            assert!(
                fake_broker_endpoint("http://127.0.0.1:1234", listen).is_err(),
                "{listen}"
            );
        }
    }
}
