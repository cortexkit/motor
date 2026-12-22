//! Resident guest RAM from the kernel's own counters.
//!
//! Reading `smaps` makes the kernel visit every resident page of the process,
//! which for a VM with many GiB in use takes tens of milliseconds, and the
//! host asks for every running VM every few seconds. The kernel already keeps
//! the process's total of resident anonymous pages (`RssAnon`), and guest RAM
//! is all of it except what the VMM itself uses: its heap, stacks and written
//! copies of private file pages, a few MiB in total. Counting only those
//! few pages and subtracting them gives the figure `smaps` would.
//!
//! This holds only for a mapping known to be guest RAM. Firecracker maps guest
//! RAM with MAP_NORESERVE and its own memory without it. `smaps` shows that as
//! the flag `nr`, but no cheaper file does. So one full reading per process
//! finds the mappings, and each later one checks in `maps` that they are still
//! there unchanged. Whatever cannot be shown to hold yields `None`, and the
//! caller reads `smaps` again.
//!
//! This figure picks the VM to stop when the host runs out of memory, so an
//! error must not make it low. A page the kernel can't show to be the VMM's own
//! counts as guest RAM, and so does memory the VMM takes during the reading.
//! Only memory it gives back in that instant, a few pages, is missed.
use super::*;
use std::ops::Range;
use std::os::unix::fs::FileExt;

/// The VMM's own private mappings add up to about 12 MiB. Far more than that
/// is not the layout described above, and costs more to count.
const VMM_MAPPINGS_LIMIT: u64 = 256 * 1024 * 1024;

/// How much the VMM may take between two reads before its memory is no longer
/// a plausible reason for a figure above the size of guest RAM.
const READ_SLACK: u64 = 16 * 1024 * 1024;

const PAGE_PRESENT: u64 = 1 << 63;
const PAGE_FILE_OR_SHARED: u64 = 1 << 61;
const PAGE_ONLY_HERE: u64 = 1 << 56;

/// The guest RAM mappings of one VMM process, as its `smaps` identified them.
#[derive(Clone)]
pub(in crate::linux::job) struct Layout {
    pub pid: u32,
    /// The process's start time, which tells it from a later one with its pid.
    pub started: u64,
    pub ranges: Vec<Range<u64>>,
}

/// Before Linux 6.17 the counters in `/proc/<pid>/status` lagged by up to
/// several MiB on a server with many CPUs, in either direction.
fn exact_counters() -> bool {
    static EXACT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *EXACT.get_or_init(|| {
        std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|release| kernel_counts_exactly(&release))
    })
}

pub(super) fn kernel_counts_exactly(release: &str) -> bool {
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    let mut number = || parts.next().and_then(|part| part.parse::<u32>().ok());
    matches!((number(), number()), (Some(major), Some(minor)) if (major, minor) >= (6, 17))
}

/// The private mappings that are not guest RAM, or `None` unless every guest
/// RAM mapping is present exactly as it was identified.
pub(super) fn vmm_mappings(maps: &str, guest: &[Range<u64>]) -> Option<Vec<Range<u64>>> {
    let mut others = Vec::new();
    let (mut found, mut length) = (0, 0u64);
    for line in maps.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let range = mapping_range(fields.first()?).ok()??;
        if guest.contains(&range) {
            if !anonymous_private_rw(&fields) {
                return None;
            }
            found += 1;
        } else if guest
            .iter()
            .any(|ram| range.start < ram.end && ram.start < range.end)
        {
            return None;
        } else if fields.get(1)?.ends_with('p') && fields.get(5) != Some(&"[vsyscall]") {
            // A shared mapping never holds anonymous pages. The vsyscall page
            // lies outside the address space `pagemap` covers.
            length = length.checked_add(range.end - range.start)?;
            others.push(range);
        }
    }
    (found == guest.len() && found > 0 && length <= VMM_MAPPINGS_LIMIT).then_some(others)
}

/// How many of these pages only this process maps and no file backs. Other
/// pages are left out, so an unclear one is counted as guest RAM instead.
fn own_pages(entries: &[u8]) -> u64 {
    entries
        .as_chunks::<8>()
        .0
        .iter()
        .map(|entry| u64::from_ne_bytes(*entry))
        .filter(|entry| {
            entry & (PAGE_PRESENT | PAGE_ONLY_HERE) == PAGE_PRESENT | PAGE_ONLY_HERE
                && entry & PAGE_FILE_OR_SHARED == 0
        })
        .count() as u64
}

fn rss_anon(status: &str) -> Option<u64> {
    let mut values = status
        .lines()
        .filter_map(|line| line.strip_prefix("RssAnon:"));
    let value = kib_field(values.next()?).ok()?;
    values.next().is_none().then_some(value)
}

impl Process {
    /// The process's start time in clock ticks since boot.
    pub(super) fn started(&self) -> Result<u64> {
        let stat = self.read("stat")?;
        // The command name can contain spaces and parentheses; the fields
        // after its last parenthesis can't.
        stat.rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().nth(19))
            .and_then(|ticks| ticks.parse().ok())
            .ok_or_else(|| Error("invalid process start time".into()))
    }

    /// Resident bytes of the guest RAM mappings, or `None` when the counters
    /// can't be shown to give what `smaps` would.
    pub(super) fn counted_guest_ram(&self, guest: &[Range<u64>]) -> Result<Option<u64>> {
        if !exact_counters() {
            return Ok(None);
        }
        let Some(others) = vmm_mappings(&self.read("maps")?, guest) else {
            return Ok(None);
        };
        let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .ok()
            .filter(|page| *page > 0)
            .ok_or_else(|| Error("unknown page size".into()))?;
        let pagemap = fs::beneath(self.directory.as_raw_fd(), "pagemap", libc::O_RDONLY, 0)?;
        let mut entries = vec![0; 64 * 1024];
        let mut own = 0u64;
        for range in others {
            let (mut offset, end) = (range.start / page * 8, range.end / page * 8);
            while offset < end {
                let length = entries.len().min((end - offset) as usize);
                pagemap.read_exact_at(&mut entries[..length], offset)?;
                own += own_pages(&entries[..length]);
                offset += length as u64;
            }
        }
        // Read the total last: memory the VMM takes in between is then
        // counted as guest RAM instead of being missed from it.
        let total = rss_anon(&self.read("status")?);
        let size: u64 = guest.iter().map(|ram| ram.end - ram.start).sum();
        Ok(total
            .and_then(|total| total.checked_sub(own.checked_mul(page)?))
            .filter(|resident| *resident <= size + READ_SLACK)
            // Guest RAM can be resident as a whole, but not beyond.
            .map(|resident| resident.min(size)))
    }
}
