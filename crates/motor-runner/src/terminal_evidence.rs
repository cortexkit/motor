//! Bounded, best-effort evidence collected before an ended unit is reset.
use super::*;

#[cfg(target_os = "linux")]
#[path = "cpu_probe.rs"]
mod cpu_probe;

#[derive(Clone, Debug, Default)]
pub(crate) struct ExecutionEvidence {
    pub(crate) output_storage_full: bool,
    pub(crate) output_incomplete: bool,
    peak: Option<u64>,
    limit: Option<u64>,
    max_events: Option<u64>,
    oom: Option<u64>,
    oom_kill: Option<u64>,
    memory_stall_usec: Option<u64>,
    cpu_usage_usec: Option<u64>,
    cpu_nr_throttled: Option<u64>,
    cpu_throttled_usec: Option<u64>,
    cpu_stall_usec: Option<u64>,
    io_stall_usec: Option<u64>,
    steal_permille_since_boot: Option<u64>,
    #[cfg(target_os = "linux")]
    boat_machine: Option<BoatMachineEvidence>,
    main_code: Option<i32>,
    main_status: Option<i32>,
    result: Option<String>,
    workspace: VolumeEvidence,
    state: VolumeEvidence,
    #[cfg(target_os = "linux")]
    disk_pressure: DiskPressure,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Default)]
pub(super) struct BoatMachineEvidence {
    probe: Option<cpu_probe::Times>,
    start_ticks: Option<CpuTicks>,
    steal_during: Option<u64>,
}

#[cfg(target_os = "linux")]
impl BoatMachineEvidence {
    pub(super) fn sample_start() -> Self {
        let probe = cpu_probe::measure();
        // The start sample precedes backend launch, so the steal interval
        // covers launch setup as well as the command but excludes the probe.
        Self {
            probe,
            start_ticks: CpuTicks::read(),
            steal_during: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct VolumeEvidence {
    bytes: Option<u64>,
    inodes: Option<u64>,
    #[cfg(target_os = "linux")]
    total_bytes: u64,
    #[cfg(target_os = "linux")]
    total_inodes: u64,
}

impl VolumeEvidence {
    fn read(path: &Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
                return Self::default();
            };
            let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } == 0 {
                #[allow(clippy::useless_conversion)]
                return Self {
                    bytes: Some(
                        u64::from(stats.f_bavail).saturating_mul(u64::from(stats.f_frsize)),
                    ),
                    inodes: Some(u64::from(stats.f_favail)),
                    #[cfg(target_os = "linux")]
                    total_bytes: u64::from(stats.f_blocks)
                        .saturating_mul(u64::from(stats.f_frsize)),
                    #[cfg(target_os = "linux")]
                    total_inodes: u64::from(stats.f_files),
                };
            }
        }
        let _ = path;
        Self::default()
    }

    #[cfg(target_os = "linux")]
    fn read_build_volume(workspace: &Path, target: &Path) -> Self {
        use std::os::unix::fs::MetadataExt;
        let Ok(target_metadata) = target.symlink_metadata() else {
            return Self::default();
        };
        // A separate mount at target has its own counters. Boat checks before
        // launch that checkout and target share one XFS project quota.
        if !target_metadata.is_dir()
            || workspace
                .metadata()
                .is_ok_and(|root| root.dev() == target_metadata.dev())
        {
            return Self::default();
        }
        Self::read(target)
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Default)]
struct DiskPressure {
    // Keep the total from the volume that supplied each minimum.
    bytes: Option<(u64, u64)>,
    inodes: Option<(u64, u64)>,
}

#[cfg(target_os = "linux")]
impl DiskPressure {
    fn observe(&mut self, sample: &VolumeEvidence) {
        fn record_low(low: &mut Option<(u64, u64)>, free: Option<u64>, total: u64) {
            if let Some(free) = free.filter(|free| low.is_none_or(|(old, _)| *free < old)) {
                *low = Some((free, total));
            }
        }
        record_low(&mut self.bytes, sample.bytes, sample.total_bytes);
        record_low(&mut self.inodes, sample.inodes, sample.total_inodes);
    }

    fn exhausted(&self) -> Option<DiskLimit> {
        // Allocations can fail with some space still available, and a sample
        // can miss zero if a failed command cleans up between polls.
        if let Some((_, total)) = self.bytes.filter(|(free, _)| *free < 64 << 20) {
            Some(DiskLimit::Bytes(total))
        } else {
            self.inodes
                .filter(|(free, _)| *free < 256)
                .map(|(_, total)| DiskLimit::Inodes(total))
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum DiskLimit {
    Bytes(u64),
    Inodes(u64),
}

#[cfg(target_os = "linux")]
impl DiskLimit {
    /// `hidden` says that the command ended with 0 all the same. A script or a
    /// pipe can hide the failed step, so the line then has to stand out.
    fn detail(self, quota: Option<(u64, u64)>, hidden: bool) -> String {
        let limit = match self {
            Self::Bytes(total) => {
                let bytes = quota.map_or(total, |(bytes, _)| bytes);
                let gib = format!("{:.2}", bytes as f64 / (1_u64 << 30) as f64);
                let gib = gib.trim_end_matches('0').trim_end_matches('.');
                format!("the disk space it may use here ({gib} GiB)")
            }
            Self::Inodes(total) => {
                let inodes = quota.map_or(total, |(_, inodes)| inodes);
                format!("the number of files it may create here ({inodes})")
            }
        };
        let hidden = if hidden {
            ", and a step may have failed because of that although the command ended with 0"
        } else {
            ""
        };
        format!("the job used up {limit}{hidden}; clean target/, or build fewer targets at once")
    }
}

fn value<T: std::fmt::Display>(value: Option<T>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "unavailable".into())
}

#[cfg(any(target_os = "linux", test))]
fn pressure_some_total(text: &str) -> Option<u64> {
    // "some" counts time when at least one task was stalled, even if others ran.
    let mut fields = text.lines().find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        (fields.next()? == "some").then_some(fields)
    })?;
    fields
        .find_map(|field| field.strip_prefix("total="))?
        .parse()
        .ok()
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug)]
struct CpuTicks {
    total: u128,
    steal: u128,
}

#[cfg(any(target_os = "linux", test))]
impl CpuTicks {
    #[cfg(target_os = "linux")]
    fn read() -> Option<Self> {
        use std::io::{BufRead, BufReader};
        let file = fs::File::open("/proc/stat").ok()?;
        Self::parse(&BufReader::new(file).lines().next()?.ok()?)
    }

    fn parse(stat: &str) -> Option<Self> {
        let mut columns = stat
            .lines()
            .next()?
            .strip_prefix("cpu ")?
            .split_ascii_whitespace();
        let mut ticks = || columns.next()?.parse::<u64>().ok().map(u128::from);
        // The guest columns after steal are already counted in user and nice.
        let mut total = 0;
        for _ in 0..7 {
            total += ticks()?;
        }
        let steal = ticks()?;
        Some(Self {
            total: total + steal,
            steal,
        })
    }

    fn steal_permille(self) -> Option<u64> {
        if self.steal > self.total {
            return None;
        }
        u64::try_from((1000 * self.steal).checked_div(self.total)?).ok()
    }

    fn since(self, before: Self) -> Option<Self> {
        Some(Self {
            total: self.total.checked_sub(before.total)?,
            steal: self.steal.checked_sub(before.steal)?,
        })
    }
}

impl ExecutionEvidence {
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn observe_test_disk_sample(&mut self, free_bytes: u64, free_inodes: u64) {
        self.disk_pressure.observe(&VolumeEvidence {
            bytes: Some(free_bytes),
            inodes: Some(free_inodes),
            total_bytes: 96 << 30,
            total_inodes: 65_536,
        });
    }

    #[cfg(target_os = "linux")]
    pub(super) fn record_machine_start(&mut self, machine: BoatMachineEvidence) {
        self.boat_machine = Some(machine);
    }

    #[cfg(target_os = "linux")]
    fn record_machine_ticks(&mut self, ticks: Option<CpuTicks>, boat_profile: bool) {
        self.steal_permille_since_boot = ticks
            .and_then(CpuTicks::steal_permille)
            .or(self.steal_permille_since_boot);
        if boat_profile {
            let machine = self.boat_machine.get_or_insert_with(Default::default);
            machine.steal_during = ticks
                .zip(machine.start_ticks)
                .and_then(|(end, start)| end.since(start)?.steal_permille());
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn runtime_timed_out(&self) -> bool {
        self.result.as_deref() == Some("timeout")
    }
    #[cfg(any(target_os = "linux", test))]
    pub(super) fn unit(&mut self, text: &str, cgroups: &Path) {
        let property = |name: &str| text.lines().find_map(|line| line.strip_prefix(name));
        self.main_code = property("ExecMainCode=").and_then(|v| v.parse().ok());
        self.main_status = property("ExecMainStatus=").and_then(|v| v.parse().ok());
        self.result = property("Result=").map(str::to_owned);
        let peak = property("MemoryPeak=")
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v != u64::MAX);
        self.peak = self.peak.into_iter().chain(peak).max();
        self.limit = property("MemoryMax=")
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v != u64::MAX)
            .or(self.limit);
        if let Some(group) = property("ControlGroup=") {
            let relative = Path::new(group.trim_start_matches('/'));
            if relative.as_os_str().is_empty()
                || relative
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return;
            }
            let group = cgroups.join(relative);
            let number = |name| {
                fs::read_to_string(group.join(name))
                    .ok()
                    .and_then(|v| v.trim().parse().ok())
            };
            self.peak = self.peak.into_iter().chain(number("memory.peak")).max();
            self.limit = number("memory.max").or(self.limit);
            if let Ok(events) = fs::read_to_string(group.join("memory.events")) {
                let count = |key| {
                    events
                        .lines()
                        .find_map(|line| line.strip_prefix(key))
                        .and_then(|v| v.trim().parse().ok())
                };
                self.max_events = count("max ").or(self.max_events);
                self.oom = count("oom ").or(self.oom);
                self.oom_kill = count("oom_kill ").or(self.oom_kill);
            }
            if let Ok(stat) = fs::read_to_string(group.join("cpu.stat")) {
                let count = |key| {
                    stat.lines()
                        .find_map(|line| line.strip_prefix(key))?
                        .trim()
                        .parse()
                        .ok()
                };
                self.cpu_usage_usec = count("usage_usec ").or(self.cpu_usage_usec);
                self.cpu_nr_throttled = count("nr_throttled ").or(self.cpu_nr_throttled);
                self.cpu_throttled_usec = count("throttled_usec ").or(self.cpu_throttled_usec);
            }
            let pressure = |name| pressure_some_total(&fs::read_to_string(group.join(name)).ok()?);
            self.memory_stall_usec = pressure("memory.pressure").or(self.memory_stall_usec);
            self.cpu_stall_usec = pressure("cpu.pressure").or(self.cpu_stall_usec);
            self.io_stall_usec = pressure("io.pressure").or(self.io_stall_usec);
        }
    }

    pub(crate) fn oom_killed(&self) -> bool {
        self.result.as_deref() == Some("oom-kill") || self.oom_kill.is_some_and(|n| n > 0)
    }

    pub(crate) fn job_limit_oom(&self) -> bool {
        // An ancestor OOM also increments a victim's oom_kill counter. Require
        // systemd's OOM result and evidence that this unit hit its own cap.
        self.result.as_deref() == Some("oom-kill")
            && (self.oom.is_some_and(|count| count > 0)
                || self
                    .peak
                    .zip(self.limit)
                    .is_some_and(|(peak, limit)| peak >= limit))
    }

    pub(crate) fn disk_full(&self) -> bool {
        self.output_storage_full
            || [&self.workspace, &self.state]
                .iter()
                .any(|v| v.bytes == Some(0) || v.inodes == Some(0))
    }

    fn memory_stall_detail(&self, run_ms: u64, vcpus: u32) -> Option<String> {
        let stall_usec = self.memory_stall_usec?;
        if stall_usec < 60_000_000 {
            return None;
        }
        let percent = (100 * u128::from(stall_usec))
            .checked_div(1000 * u128::from(run_ms))?
            .min(100);
        if percent < 20 {
            return None;
        }
        let mib = |bytes: u64| bytes / (1 << 20);
        let figures = match (self.peak.map(mib), self.limit.map(mib)) {
            (Some(peak), Some(limit)) => format!(" (peak {peak} MiB, limit {limit} MiB)"),
            (Some(peak), None) => format!(" (peak {peak} MiB)"),
            (None, Some(limit)) => format!(" (limit {limit} MiB)"),
            (None, None) => String::new(),
        };
        // The broker chooses a server and knows its per-job maximum; the runner
        // should not guess a size.
        Some(format!("the job waited for memory during {percent}% of its run{figures}; ask for more memory (linux,{vcpus}c,<N>gb) or run less at once"))
    }

    fn detail(&self) -> String {
        let hit = if self.max_events.is_some_and(|n| n > 0)
            || self
                .peak
                .zip(self.limit)
                .is_some_and(|(peak, limit)| peak >= limit)
        {
            Some(true)
        } else {
            self.max_events.map(|_| false)
        };
        let millis = |usec: Option<u64>| value(usec.map(|n| n / 1000));
        format!("memory.peak={} memory.max={} memory.max_hit={} memory.events[last_available,max={},oom={},oom_kill={}] memory[stall_ms={}] cpu[usage_ms={},throttled={},throttled_ms={},stall_ms={}] io[stall_ms={}] {} ExecMainCode={} ExecMainStatus={} workspace[free_bytes={},free_inodes={}] runner_state[free_bytes={},free_inodes={}]",
            value(self.peak), value(self.limit), value(hit), value(self.max_events), value(self.oom), value(self.oom_kill),
            millis(self.memory_stall_usec), millis(self.cpu_usage_usec), value(self.cpu_nr_throttled), millis(self.cpu_throttled_usec),
            millis(self.cpu_stall_usec), millis(self.io_stall_usec), self.machine_detail(),
            value(self.main_code), value(self.main_status), value(self.workspace.bytes), value(self.workspace.inodes), value(self.state.bytes), value(self.state.inodes))
    }

    fn machine_detail(&self) -> String {
        let since_boot = value(self.steal_permille_since_boot);
        #[cfg(target_os = "linux")]
        if let Some(machine) = &self.boat_machine {
            return format!(
                "machine[steal_permille_since_boot={since_boot},steal_permille_during_job={},probe_us={}]",
                value(machine.steal_during),
                value(machine.probe.map(|t| format!("{}/{}", t.wall_us, t.cpu_us))),
            );
        }
        format!("machine[steal_permille_since_boot={since_boot}]")
    }
}

impl Runner {
    pub(crate) fn execution_evidence(&self, job: &Job) -> ExecutionEvidence {
        // The live unit monitor caps its polling delay at one second. Keep its
        // last counters if a stop removes the cgroup before this read.
        let mut evidence = job.execution_evidence.clone().unwrap_or_default();
        #[cfg(any(target_os = "linux", test))]
        if !self.core.config.windows_instance()
            && (self.core.config.isolate_jobs || self.core.config.boat_profile)
        {
            if let Some(unit) = job.process.and_then(|p| p.unit) {
                evidence.limit = evidence.limit.or(Some(self.job_unit_memory_max(job)));
                let unit = self.core.backend.unit_name(&self.core.config, unit);
                if let Ok(output) = backend::systemctl(&self.core.config, &[
                    "show", "--property=ControlGroup,MemoryPeak,MemoryMax,Result,ExecMainCode,ExecMainStatus", &unit,
                ]) {
                    if output.status.success() {
                        evidence.unit(&String::from_utf8_lossy(&output.stdout), Path::new("/sys/fs/cgroup"));
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        evidence.record_machine_ticks(CpuTicks::read(), self.core.config.boat_profile);
        let workspace = crate::caller_path::evidence_volume(&self.core.config, job);
        evidence.workspace = VolumeEvidence::read(&workspace);
        #[cfg(target_os = "linux")]
        if job.request.is_some() && !self.core.config.windows_instance() {
            evidence.disk_pressure.observe(&evidence.workspace);
            evidence
                .disk_pressure
                .observe(&VolumeEvidence::read_build_volume(
                    &workspace,
                    &workspace.join("target"),
                ));
        }
        evidence.state = VolumeEvidence::read(&self.core.trees.state);
        evidence
    }

    pub(super) fn output_terminal_advice(
        &self,
        job: &Job,
        evidence: &ExecutionEvidence,
        ended_ms: u64,
        oom_stopped: bool,
    ) {
        if oom_stopped {
            return;
        }
        if let Some(detail) = job.started_ms.and_then(|start| {
            evidence.memory_stall_detail(ended_ms.saturating_sub(start), job.weight)
        }) {
            self.output_terminal_note(job, &detail);
        }
        #[cfg(target_os = "linux")]
        if !evidence.output_storage_full {
            self.output_disk_limit(job, evidence);
        }
    }

    #[cfg(target_os = "linux")]
    fn output_disk_limit(&self, job: &Job, evidence: &ExecutionEvidence) {
        let Some(limit) = evidence.disk_pressure.exhausted() else {
            return;
        };
        let failed = matches!(job.kill, Some((Killed::Deadline, _)))
            || evidence.runtime_timed_out()
            || self
                .core
                .inner
                .lock()
                .unwrap()
                .exit_statuses
                .get(&job.id)
                .is_some_and(|exit| !exit.success());
        let quota = if self.core.config.boat_profile {
            // XFS clamps statvfs totals to the filesystem as well as the
            // project. Name the lease limit even when it is the larger one.
            let Some(limits) = crate::boat_quota::lease_limits(&self.core.trees.state, job.id)
            else {
                return;
            };
            Some(limits)
        } else {
            None
        };
        self.output_terminal_note(job, &limit.detail(quota, !failed));
    }

    fn output_terminal_note(&self, job: &Job, detail: &str) {
        // Job output need not end in a newline. Keep the runner's note on its
        // own line, and never retire command output to make room for it.
        let line = format!("\nrunner: {detail}\n");
        let id = job.id;
        let log = self.job_log(id);
        let write = log.write_for_output();
        let stream = OutputStream::Stderr;
        let used = self.core.inner.lock().unwrap().jobs[&id].output_bytes;
        let pending =
            log.output_streams.lock().unwrap()[Self::output_stream_index(&stream)].pending_len();
        if pending != 0 || used.saturating_add(line.len() as u64) > REPLAY_BYTES {
            return;
        }
        // Sequence the note before publishing the terminal, once per finish
        // even if the terminal save has to be retried.
        if let Err(error) = self.output_at_locked(id, stream, line.as_bytes(), None, &log, &write) {
            tracing::warn!(job_id = %id, %error, "runner advice could not be appended to job output");
        }
    }

    pub(crate) fn explained_terminal(
        &self,
        job: &Job,
        rule: &str,
        reason: &str,
        evidence: &ExecutionEvidence,
    ) -> String {
        let floor = self.core.config.free_space_floor_bytes;
        let mut withdrawal = String::new();
        if self.core.config.boat_profile {
            if evidence.state.bytes.is_some_and(|free| free < floor) {
                withdrawal =
                    format!(" withdrawal=disk_below_floor volume=runner_state floor_bytes={floor}");
            }
            // The endpoint and runner share this root-owned runtime directory.
            // Only retain a withdrawal observed during this job, not a previous lease.
            if let Ok(file) =
                crate::filesystem::read_nofollow(Path::new("/run/motor/endpoint-withdrawal.json"))
            {
                let mut bytes = Vec::new();
                let _ = file.take(4097).read_to_end(&mut bytes);
                if let Ok(record) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    if record["at_ms"]
                        .as_u64()
                        .is_some_and(|at| at >= job.started_ms.unwrap_or(u64::MAX))
                    {
                        if let Some(rule) = record["rule"].as_str() {
                            withdrawal = format!(
                                " withdrawal={}",
                                rule.chars().take(160).collect::<String>()
                            );
                        }
                    }
                }
            }
        }
        // The fixed prefix is for callers, not free text. An environment
        // value such as "disk_full" must not redact the rule itself.
        let prefix = if rule == "disk_full" && evidence.output_incomplete {
            "rule=disk_full; output_incomplete=true;".to_owned()
        } else {
            format!("rule={rule};")
        };
        let reason: String = reason.chars().take(512).collect();
        let mut detail = self.safe_refusal_detail(
            format!("{}{}; {reason}", evidence.detail(), withdrawal),
            job.request.iter().flat_map(|r| r.env.values().cloned()),
        );
        let mut end = detail
            .len()
            .min(REFUSAL_DETAIL_MAX_BYTES - prefix.len() - 1);
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail.truncate(end);
        format!("{prefix} {detail}")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn runtime_expiry_is_distinct_from_exit_zero_and_other_unit_failures() {
        let mut evidence = super::ExecutionEvidence::default();
        for (result, expired) in [("success", false), ("oom-kill", false), ("timeout", true)] {
            evidence.unit(
                &format!("Result={result}\nExecMainCode=1\nExecMainStatus=0\n"),
                std::path::Path::new("/sys/fs/cgroup"),
            );
            assert_eq!(evidence.runtime_timed_out(), expired);
        }
    }
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn disk_pressure_keeps_the_lowest_samples_with_their_own_totals() {
        let mut pressure = DiskPressure::default();
        for (bytes, inodes, total_bytes, total_inodes) in [
            (Some(512 << 20), Some(43), 96 << 30, 65_536),
            (Some(17 << 20), Some(873), 32 << 30, 20_000),
            (Some(512 << 20), Some(738), 128 << 30, 131_072),
        ] {
            pressure.observe(&VolumeEvidence {
                bytes,
                inodes,
                total_bytes,
                total_inodes,
            });
        }
        pressure.observe(&VolumeEvidence::default());
        assert_eq!(pressure.bytes, Some((17 << 20, 32 << 30)));
        assert_eq!(pressure.inodes, Some((43, 65_536)));
        assert_eq!(pressure.exhausted(), Some(DiskLimit::Bytes(32 << 30)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disk_pressure_uses_strict_space_and_inode_thresholds() {
        for delta in [-1, 0, 1] {
            let mut evidence = ExecutionEvidence::default();
            evidence.observe_test_disk_sample(((64 << 20) + delta) as u64, 256);
            assert_eq!(
                evidence.disk_pressure.exhausted(),
                (delta < 0).then_some(DiskLimit::Bytes(96 << 30)),
            );
            let mut evidence = ExecutionEvidence::default();
            evidence.observe_test_disk_sample(64 << 20, (256 + delta) as u64);
            assert_eq!(
                evidence.disk_pressure.exhausted(),
                (delta < 0).then_some(DiskLimit::Inodes(65_536)),
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn build_volume_is_probed_only_when_its_device_differs() {
        let scratch = cortexkit_test_support::ScratchDir::new("build-volume-evidence");
        let target = scratch.path().join("target");
        fs::create_dir(&target).unwrap();
        assert!(VolumeEvidence::read(&target).bytes.is_some());
        assert!(VolumeEvidence::read_build_volume(scratch.path(), &target)
            .bytes
            .is_none());

        // /proc is a second filesystem on Linux. No mount privileges or
        // writes outside the scratch directory are needed to test the probe.
        assert_eq!(
            VolumeEvidence::read_build_volume(scratch.path(), Path::new("/proc")).bytes,
            Some(0),
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disk_advice_names_boat_lease_limits_instead_of_clamped_volume_totals() {
        let lease = Some((81 << 29, 90_000));
        assert_eq!(
            DiskLimit::Bytes(20 << 30).detail(lease, false),
            "the job used up the disk space it may use here (40.5 GiB); clean target/, or build fewer targets at once",
        );
        assert_eq!(
            DiskLimit::Inodes(50_000).detail(lease, false),
            "the job used up the number of files it may create here (90000); clean target/, or build fewer targets at once",
        );
    }

    #[test]
    fn only_a_systemd_oom_under_the_units_own_limit_is_job_limit() {
        for (result, peak, oom, expected) in [
            ("oom-kill", 2048, Some(1), true),
            ("oom-kill", 4096, None, true),
            ("oom-kill", 2048, Some(0), false),
            ("success", 4096, Some(1), false),
        ] {
            let evidence = ExecutionEvidence {
                result: Some(result.into()),
                peak: Some(peak),
                limit: Some(4096),
                oom,
                oom_kill: Some(1),
                ..Default::default()
            };
            assert_eq!(evidence.job_limit_oom(), expected);
        }
    }

    #[test]
    fn ancestor_slice_oom_keeps_victim_counters_and_vcpu_advice() {
        let scratch = cortexkit_test_support::ScratchDir::new("ancestor-oom-evidence");
        let group = scratch.path().join("job.service");
        fs::create_dir(&group).unwrap();
        // An ancestor's limit can kill a process without the job's own max or
        // oom counters increasing. The victim still gets an oom_kill event.
        fs::write(group.join("memory.events"), "max 0\noom 0\noom_kill 1\n").unwrap();
        let mut evidence = ExecutionEvidence::default();
        evidence.unit(
            "ControlGroup=/job.service\nMemoryMax=17179869184\nResult=signal\n",
            scratch.path(),
        );
        assert!(evidence.oom_killed());
        assert!(evidence.detail().contains("max=0,oom=0,oom_kill=1"));
        let config = Config::new("unused", "main");
        assert!(
            oom_memory_limit_detail(&config, 2, 80, crate::systemd::NO_JOB_MEMORY_BUDGET)
                .contains("Request more vCPUs")
        );
    }

    #[test]
    fn terminal_evidence_keeps_last_cgroup_counters_when_unit_vanishes() {
        let scratch = cortexkit_test_support::ScratchDir::new("terminal-evidence");
        let group = scratch.path().join("motor-job.service");
        fs::create_dir(&group).unwrap();
        for (name, contents) in [
            ("memory.peak", "12500000000"),
            ("memory.max", "12500000000"),
            ("memory.pressure", "some avg10=1.00 total=9000\n"),
            (
                "memory.events",
                "low 0\nhigh 0\nmax 53\noom 2\noom_kill 1\noom_group_kill 0\n",
            ),
            (
                "cpu.stat",
                "usage_usec 1250123\nuser_usec 900000\nnr_periods 75\nnr_throttled 23\nthrottled_usec 175987\n",
            ),
            (
                "cpu.pressure",
                "some avg10=1.00 avg60=2.00 avg300=3.00 total=42123\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=9000\n",
            ),
            (
                "io.pressure",
                "some avg10=1.00 avg60=2.00 avg300=3.00 total=575678\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=5000\n",
            ),
        ] {
            fs::write(group.join(name), contents).unwrap();
        }
        let mut evidence = ExecutionEvidence::default();
        evidence.unit(
            "ControlGroup=/motor-job.service\nExecMainCode=0\nExecMainStatus=0\n",
            scratch.path(),
        );
        assert!(evidence.detail().contains("memory[stall_ms=9]"));
        fs::write(
            group.join("memory.pressure"),
            "full avg10=0.00 total=8000\nsome avg10=41.00 total=123456789\n",
        )
        .unwrap();
        evidence.unit("ControlGroup=/motor-job.service\n", scratch.path());
        fs::remove_dir_all(&group).unwrap();
        for control_group in ["/motor-job.service", ""] {
            evidence.unit(
                &format!("ControlGroup={control_group}\nMemoryPeak=0\nExecMainCode=2\nExecMainStatus=9\nResult=oom-kill\n"),
                scratch.path(),
            );
            assert!(evidence.oom_killed());
            let detail = evidence.detail();
            assert!(detail.contains("memory.peak=12500000000"), "{detail}");
            assert!(detail.contains("memory.max_hit=true"), "{detail}");
            assert!(
                detail.contains(concat!(
                    "max=53,oom=2,oom_kill=1] memory[stall_ms=123456] ",
                    "cpu[usage_ms=1250,throttled=23,throttled_ms=175,stall_ms=42] ",
                    "io[stall_ms=575] machine[steal_permille_since_boot=unavailable] ",
                    "ExecMainCode=2 ExecMainStatus=9",
                )),
                "{detail}"
            );
        }
    }

    #[test]
    fn terminal_evidence_marks_missing_or_malformed_counters_unavailable() {
        let scratch = cortexkit_test_support::ScratchDir::new("missing-terminal-evidence");
        let group = scratch.path().join("motor-job.service");
        fs::create_dir(&group).unwrap();
        let expected = concat!(
            "memory[stall_ms=unavailable] ",
            "cpu[usage_ms=unavailable,throttled=unavailable,throttled_ms=unavailable,stall_ms=unavailable] ",
            "io[stall_ms=unavailable] machine[steal_permille_since_boot=unavailable]",
        );
        let sample = || {
            let mut evidence = ExecutionEvidence::default();
            evidence.unit("ControlGroup=/motor-job.service\n", scratch.path());
            assert_eq!(evidence.memory_stall_detail(100_000, 8), None);
            evidence.detail()
        };
        let detail = sample();
        assert!(detail.contains(expected), "{detail}");

        fs::write(
            group.join("memory.pressure"),
            "some total=malformed\nfull total=60000000\n",
        )
        .unwrap();
        fs::write(
            group.join("cpu.stat"),
            "usage_usec 5 malformed\nnr_throttled -1\n",
        )
        .unwrap();
        fs::write(
            group.join("cpu.pressure"),
            "some total=malformed\nfull total=5000\n",
        )
        .unwrap();
        fs::write(
            group.join("io.pressure"),
            "some avg10=1.00\nfull total=5000\n",
        )
        .unwrap();
        let detail = sample();
        assert!(detail.contains(expected), "{detail}");
    }

    #[test]
    fn memory_stall_advice_requires_both_sixty_seconds_and_twenty_percent() {
        for (stall_usec, run_ms, percent) in [
            (60_000_000, 300_001, None),
            (60_000_000, 300_000, Some(20)),
            (60_000_001, 300_000, Some(20)),
            (123_000_000, 300_000, Some(41)),
            (59_999_999, 100_000, None),
            (59_000_000, 59_000, None),
            (60_000_000, 0, None),
        ] {
            let evidence = ExecutionEvidence {
                memory_stall_usec: Some(stall_usec),
                ..Default::default()
            };
            let expected = percent.map(|p| {
                format!("the job waited for memory during {p}% of its run; ask for more memory (linux,8c,<N>gb) or run less at once")
            });
            assert_eq!(evidence.memory_stall_detail(run_ms, 8), expected);
        }
    }

    #[test]
    fn machine_steal_uses_only_the_first_eight_aggregate_cpu_columns() {
        let stat = "cpu  100 20 200 500 30 40 60 50 95 19\ncpu0 100 20 200 500 30 40 60 0 95 19\n";
        let steal_permille_since_boot =
            |stat| CpuTicks::parse(stat).and_then(CpuTicks::steal_permille);
        let evidence = ExecutionEvidence {
            steal_permille_since_boot: steal_permille_since_boot(stat),
            ..Default::default()
        };
        let detail = evidence.detail();
        assert!(
            detail.contains("machine[steal_permille_since_boot=50]"),
            "{detail}"
        );
        assert_eq!(steal_permille_since_boot("cpu 1 0 0 0 0 0 0 0"), Some(0));
        for stat in [
            "",
            "cpu0 100 20 200 500 30 40 60 50",
            "cpu 100 20 200 500 30 40 60",
            "cpu 100 20 200 unknown 30 40 60 50",
            "cpu 0 0 0 0 0 0 0 0",
        ] {
            assert_eq!(steal_permille_since_boot(stat), None, "{stat:?}");
        }
    }

    #[test]
    fn machine_steal_during_job_uses_counter_deltas() {
        let before = CpuTicks::parse("cpu 100 20 200 500 30 40 60 50").unwrap();
        let steal_since = |after| CpuTicks::parse(after)?.since(before)?.steal_permille();
        assert_eq!(steal_since("cpu 100 20 200 590 30 40 60 60"), Some(100));
        assert_eq!(steal_since("cpu 100 20 200 600 30 40 60 50"), Some(0));
        assert_eq!(steal_since("cpu 100 20 200 500 30 40 60 50"), None);
        assert_eq!(steal_since("cpu 100 20 200 600 30 40 60 49"), None);
        assert_eq!(steal_since("cpu 100 20 200 490 30 40 60 70"), None);
        assert_eq!(steal_since("cpu 100 20 200 500 30 40 60"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn boat_machine_detail_formats_values_and_missing_samples() {
        let mut evidence = ExecutionEvidence::default();
        evidence.record_machine_ticks(None, true);
        assert_eq!(
            evidence.machine_detail(),
            "machine[steal_permille_since_boot=unavailable,steal_permille_during_job=unavailable,probe_us=unavailable]"
        );

        evidence.record_machine_start(BoatMachineEvidence {
            probe: Some(cpu_probe::Times {
                wall_us: 81_234,
                cpu_us: 80_990,
            }),
            start_ticks: CpuTicks::parse("cpu 100 20 200 500 30 40 60 50"),
            steal_during: None,
        });
        evidence.record_machine_ticks(CpuTicks::parse("cpu 100 20 200 590 30 40 60 60"), true);
        assert_eq!(
            evidence.machine_detail(),
            "machine[steal_permille_since_boot=54,steal_permille_during_job=100,probe_us=81234/80990]"
        );
        evidence.record_machine_ticks(None, true);
        assert_eq!(
            evidence.machine_detail(),
            "machine[steal_permille_since_boot=54,steal_permille_during_job=unavailable,probe_us=81234/80990]"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn non_boat_terminal_detail_is_unchanged() {
        let mut evidence = ExecutionEvidence::default();
        evidence.record_machine_ticks(CpuTicks::parse("cpu 100 20 200 500 30 40 60 50"), false);
        assert_eq!(
            evidence.detail(),
            concat!(
                "memory.peak=unavailable memory.max=unavailable memory.max_hit=unavailable ",
                "memory.events[last_available,max=unavailable,oom=unavailable,oom_kill=unavailable] ",
                "memory[stall_ms=unavailable] ",
                "cpu[usage_ms=unavailable,throttled=unavailable,throttled_ms=unavailable,stall_ms=unavailable] ",
                "io[stall_ms=unavailable] machine[steal_permille_since_boot=50] ",
                "ExecMainCode=unavailable ExecMainStatus=unavailable ",
                "workspace[free_bytes=unavailable,free_inodes=unavailable] ",
                "runner_state[free_bytes=unavailable,free_inodes=unavailable]"
            )
        );
    }
}
