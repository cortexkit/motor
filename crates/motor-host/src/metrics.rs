//! Best-effort observations, collected away from heartbeat and admission work.
#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::Result;
use motor_lease::metrics::*;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SAMPLE_INTERVAL_MS: u64 = 60_000;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(SAMPLE_INTERVAL_MS);

pub(crate) fn start_on<T>(os: &str, start_sampler: impl FnOnce() -> T) -> Option<T> {
    if os == "linux" {
        Some(start_sampler())
    } else {
        tracing::info!(os, "host metrics disabled: host counters require Linux; the runner reports its own metrics");
        None
    }
}

#[derive(Clone, Default)]
pub(crate) struct LatestSample(Arc<Mutex<Option<HostMetrics>>>);

impl LatestSample {
    pub(crate) fn publish(&self, sample: HostMetrics) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some(sample);
        }
    }

    pub(crate) fn try_take(&self) -> Option<HostMetrics> {
        self.0.try_lock().ok()?.take()
    }
}

pub(crate) struct HeartbeatMetrics {
    latest: LatestSample,
    // Monotonic time prevents a forward wall-clock change from shortening the interval.
    since: Instant,
    last_signing_ms: Option<u64>,
    #[cfg(test)]
    monotonic_clock: Option<Box<dyn Fn() -> Instant + Send + Sync>>,
}

impl HeartbeatMetrics {
    pub(crate) fn new(latest: LatestSample) -> Self {
        Self {
            latest,
            since: Instant::now(),
            last_signing_ms: None,
            #[cfg(test)]
            monotonic_clock: None,
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_elapsed_clock(
        mut self,
        elapsed_ms: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        let start = self.since;
        self.monotonic_clock = Some(Box::new(move || {
            start + Duration::from_millis(elapsed_ms.load(std::sync::atomic::Ordering::Relaxed))
        }));
        self
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(clock) = &self.monotonic_clock {
            return clock();
        }
        Instant::now()
    }

    pub(crate) fn try_take_due(&self, signing_ms: u64) -> Option<HostMetrics> {
        if self.now().saturating_duration_since(self.since) < SAMPLE_INTERVAL
            || self
                .last_signing_ms
                .is_some_and(|last| signing_ms.saturating_sub(last) < SAMPLE_INTERVAL_MS)
        {
            return None;
        }
        self.latest.try_take()
    }

    pub(crate) fn mark_signed(&mut self, signing_ms: u64) {
        self.since = self.now();
        self.last_signing_ms = Some(signing_ms);
    }
}

pub(crate) fn start_sampler(storage: PathBuf) -> LatestSample {
    let latest = LatestSample::default();
    let slot = latest.clone();
    std::thread::spawn(move || {
        let mut sampler = Sampler::default();
        // Prime CPU counters so the first published busy_pct describes an interval.
        let _ = sampler.sample(&storage, crate::server::unix_ms());
        loop {
            std::thread::sleep(SAMPLE_INTERVAL);
            match sampler.sample(&storage, crate::server::unix_ms()) {
                Ok(sample) => slot.publish(sample),
                Err(_) => tracing::warn!("host_metrics_sample_failed"),
            }
        }
    });
    latest
}

#[derive(Default)]
pub struct Sampler {
    #[cfg(target_os = "linux")]
    previous_cpu: Option<(u64, u64)>,
}

impl Sampler {
    #[cfg(target_os = "linux")]
    pub fn sample(&mut self, storage: &Path, now_ms: u64) -> Result<HostMetrics> {
        let stat = std::fs::read_to_string("/proc/stat")?;
        let (total, idle) = cpu_ticks(&stat)?;
        let (old_total, old_idle) = self
            .previous_cpu
            .replace((total, idle))
            .unwrap_or((total, idle));
        let elapsed = total.saturating_sub(old_total);
        let busy = elapsed.saturating_sub(idle.saturating_sub(old_idle));
        let load: f64 = std::fs::read_to_string("/proc/loadavg")?
            .split_whitespace()
            .next()
            .context("load1")?
            .parse()?;
        let mut sample = HostMetrics {
            at_ms: now_ms,
            cpu: Some(Cpu {
                threads: stat
                    .lines()
                    .filter(|l| {
                        l.strip_prefix("cpu")
                            .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_digit()))
                    })
                    .count() as u64,
                busy_pct: busy
                    .saturating_mul(100)
                    .checked_div(elapsed)
                    .unwrap_or(0)
                    .min(100),
                load1: Some((load * 100.0).round() / 100.0),
            }),
            mem: Some(memory(&std::fs::read_to_string("/proc/meminfo")?)?),
            disks: vec![disk(Path::new("/"))?],
            tenants: vec![],
            runners: vec![],
            pressure: pressure(Path::new("/proc/pressure")),
        };
        // Mount names are the only paths allowed by the wire contract. Never
        // publish the configured storage path, which can contain tenant data.
        let mounts = std::fs::read_to_string("/proc/self/mounts")?;
        if let Some(mount) = storage_mount(&mounts, storage) {
            if mount != Path::new("/") {
                sample.disks.push(disk(&mount)?);
            }
        }
        Ok(sample)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn sample(&mut self, _storage: &Path, now_ms: u64) -> Result<HostMetrics> {
        Ok(without_host_counters(now_ms))
    }
}

#[cfg(any(not(target_os = "linux"), test))]
fn without_host_counters(at_ms: u64) -> HostMetrics {
    HostMetrics {
        at_ms,
        cpu: None,
        mem: None,
        disks: Vec::new(),
        tenants: Vec::new(),
        runners: Vec::new(),
        pressure: None,
    }
}

#[cfg(target_os = "linux")]
const PRESSURE_FILES: [&str; 3] = ["cpu", "memory", "io"];

#[cfg(target_os = "linux")]
fn pressure(directory: &Path) -> Option<Pressure> {
    let [cpu, memory, io] =
        PRESSURE_FILES.map(|file| std::fs::read_to_string(directory.join(file)).ok());
    let (cpu, memory, io) = (cpu?, memory?, io?);
    let pressure = Pressure {
        cpu_some: psi_avg10(&cpu, "some")?,
        mem_some: psi_avg10(&memory, "some")?,
        mem_full: psi_avg10(&memory, "full")?,
        io_some: psi_avg10(&io, "some")?,
        io_full: psi_avg10(&io, "full")?,
    };
    pressure.is_valid().then_some(pressure)
}

#[cfg(target_os = "linux")]
fn psi_avg10(text: &str, kind: &str) -> Option<f64> {
    text.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != kind {
            return None;
        }
        fields
            .find_map(|field| field.strip_prefix("avg10="))?
            .parse()
            .ok()
    })
}

#[cfg(target_os = "linux")]
fn cpu_ticks(stat: &str) -> Result<(u64, u64)> {
    // guest and guest_nice are already included in user and nice.
    let ticks: Vec<u64> = stat
        .lines()
        .next()
        .context("cpu counters")?
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()?;
    anyhow::ensure!(ticks.len() >= 5, "cpu counters");
    Ok((ticks.iter().sum(), ticks[3] + ticks[4]))
}

#[cfg(target_os = "linux")]
fn memory(info: &str) -> Result<Memory> {
    let kib = |name: &str| -> Result<u64> {
        Ok(info
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .context("memory counter")?
            .split_whitespace()
            .next()
            .context("memory value")?
            .parse()?)
    };
    Ok(Memory {
        total_mib: kib("MemTotal:")? / 1024,
        avail_mib: kib("MemAvailable:")? / 1024,
    })
}

#[cfg(target_os = "linux")]
fn storage_mount(mounts: &str, storage: &Path) -> Option<std::path::PathBuf> {
    mounts
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter(|m| !m.contains('\\'))
        .map(std::path::PathBuf::from)
        .filter(|m| storage.starts_with(m))
        .max_by_key(|m| m.as_os_str().len())
}

#[cfg(target_os = "linux")]
fn disk(mount: &Path) -> Result<Disk> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(mount.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the whole result on success; the path is NUL terminated.
    anyhow::ensure!(
        unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } == 0,
        "disk counters"
    );
    let stat = unsafe { stat.assume_init() };
    Ok(Disk {
        mount: mount.to_str().context("mount encoding")?.into(),
        total_gib: stat.f_blocks.saturating_mul(stat.f_frsize) >> 30,
        free_gib: stat.f_bavail.saturating_mul(stat.f_frsize) >> 30,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn unavailable_host_counters_encode_as_null_instead_of_zero() {
        let at = 100;
        let body = without_host_counters(at).encode(at).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"at_ms":100,"cpu":null,"mem":null,"disks":[],"tenants":[],"runners":[]}),
        );
        assert!(serde_json::from_slice::<HostMetrics>(&body).is_ok());
    }

    const CPU_PSI: &str = "some avg10=0.00 avg60=0.01 avg300=0.05 total=2435237\n";
    const MEMORY_PSI: &str = "some avg10=1.23 avg60=2.34 avg300=3.45 total=1234567\nfull avg10=0.12 avg60=0.23 avg300=0.34 total=12345\n";
    const IO_PSI: &str = "some avg10=45.67 avg60=34.56 avg300=23.45 total=9876543\nfull avg10=8.90 avg60=7.89 avg300=6.78 total=123456\n";

    fn write_psi(directory: &Path) {
        std::fs::create_dir_all(directory).unwrap();
        for (file, text) in PRESSURE_FILES
            .into_iter()
            .zip([CPU_PSI, MEMORY_PSI, IO_PSI])
        {
            std::fs::write(directory.join(file), text).unwrap();
        }
    }

    #[test]
    fn pressure_reads_kernel_avg10_with_or_without_cpu_full() {
        let scratch = tempfile::tempdir_in(cortexkit_test_support::scratch_root()).unwrap();
        write_psi(scratch.path());
        let expected = Pressure {
            cpu_some: 0.0,
            mem_some: 1.23,
            mem_full: 0.12,
            io_some: 45.67,
            io_full: 8.9,
        };
        assert_eq!(pressure(scratch.path()), Some(expected.clone()));
        std::fs::write(
            scratch.path().join("cpu"),
            format!("{CPU_PSI}full avg10=0.09 avg60=0.08 avg300=0.07 total=123\n"),
        )
        .unwrap();
        assert_eq!(pressure(scratch.path()), Some(expected));
    }

    #[test]
    fn a_missing_or_malformed_pressure_file_omits_the_object() {
        let scratch = tempfile::tempdir_in(cortexkit_test_support::scratch_root()).unwrap();
        let host = scratch.path();
        for file in PRESSURE_FILES {
            write_psi(host);
            assert!(pressure(host).is_some());
            std::fs::remove_file(host.join(file)).unwrap();
            assert!(pressure(host).is_none());
            for malformed in [
                "some avg60=0.00 total=1\nfull avg10=0.00\n",
                "some avg10=bad\nfull avg10=0.00\n",
                "some avg10=NaN\nfull avg10=0.00\n",
                "some avg10=100.01\nfull avg10=0.00\n",
                "some avg10=1.234\nfull avg10=0.00\n",
                "full avg10=0.00\n",
            ] {
                std::fs::write(host.join(file), malformed).unwrap();
                assert!(pressure(host).is_none(), "{file}: {malformed}");
            }
            if file != "cpu" {
                std::fs::write(host.join(file), CPU_PSI).unwrap();
                assert!(pressure(host).is_none(), "full line is required");
            }
        }
    }

    #[test]
    fn proc_counters_use_available_memory_and_do_not_double_count_guest_cpu() {
        assert_eq!(
            cpu_ticks("cpu 10 20 30 40 50 60 70 80 900 1000\ncpu0 1").unwrap(),
            (360, 90)
        );
        let mem = memory("MemTotal: 8192 kB\nMemFree: 1 kB\nMemAvailable: 4096 kB\n").unwrap();
        assert_eq!((mem.total_mib, mem.avail_mib), (8, 4));
        let mounts = "root / xfs rw 0 0\ndisk /srv xfs rw 0 0\ndisk2 /srv/build xfs rw 0 0\n";
        assert_eq!(
            storage_mount(mounts, Path::new("/srv/build/tenant-data")).unwrap(),
            Path::new("/srv/build")
        );
        assert_eq!(
            storage_mount(mounts, Path::new("/srv/build-other")).unwrap(),
            Path::new("/srv")
        );
    }
}

#[cfg(test)]
mod startup_tests {
    use super::start_on;

    #[test]
    fn only_linux_starts_and_supplies_a_metrics_sampler() {
        for os in ["macos", "windows"] {
            let sampler = start_on::<()>(os, || panic!("started host metrics on {os}"));
            assert!(sampler.is_none(), "enabled metrics push on {os}");
        }
        assert_eq!(start_on("linux", || 42), Some(42));
    }
}

#[cfg(test)]
mod slot_tests {
    use super::*;

    #[test]
    fn a_busy_slot_does_not_make_the_sender_wait_or_drop_the_sample() {
        let latest = LatestSample::default();
        latest.publish(without_host_counters(42));
        let guard = latest.0.lock().unwrap();
        let reader = latest.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || tx.send(reader.try_take()).unwrap());
        let result = rx.recv_timeout(Duration::from_secs(5));
        drop(guard);
        worker.join().unwrap();
        assert!(result.unwrap().is_none());
        assert_eq!(latest.try_take().unwrap().at_ms, 42);
    }

    #[test]
    fn a_poisoned_slot_is_treated_as_unavailable() {
        let latest = LatestSample::default();
        let writer = latest.clone();
        assert!(std::thread::spawn(move || {
            let _guard = writer.0.lock().unwrap();
            panic!("poison the metrics slot");
        })
        .join()
        .is_err());
        latest.publish(without_host_counters(42));
        assert!(latest.try_take().is_none());
    }
}
