use super::*;
use std::io::BufRead;
use std::os::unix::{fs::symlink, net::UnixListener};

// Synthetic, not an operator capture. RAM flags follow Firecracker v1.17.0
// src/vmm/src/vstate/memory.rs:884-960,261-296; the read-only shared pmem
// mapping follows src/vmm/src/devices/virtio/pmem/device.rs:181-255.
const SYNTHETIC: &str = include_str!("synthetic-firecracker-1.17.smaps");

// A real capture: /proc/<pid>/smaps of the Firecracker 1.17.0 process of a
// production-booted job VM (3072 MiB guest RAM, 2 vCPUs, the toolchain image
// on pmem) while a job ran, on a Linux 7.0 hosted server.
const CAPTURED: &str = include_str!("captured-firecracker-1.17.smaps");

#[test]
fn captured_smaps_counts_one_guest_ram_mapping_not_pmem_heap_or_memfd() {
    // Exactly one MAP_NORESERVE anonymous private mapping of the configured RAM;
    // the 32 GiB shared toolchain mapping, heap and memfd are not guest RAM.
    assert_eq!(
        guest_resident_bytes(CAPTURED, 3072).unwrap(),
        782_636 * 1024
    );
    assert!(guest_resident_bytes(CAPTURED, 3071).is_err());
    assert!(guest_resident_bytes(CAPTURED, 4096).is_err());
}

#[test]
fn synthetic_smaps_counts_only_guest_ram_never_resident_pmem_or_heap() {
    assert_eq!(
        guest_resident_bytes(SYNTHETIC, 256).unwrap(),
        128 * 1024 * 1024
    );
    let false_pmem = SYNTHETIC.replace("900000 kB", "1048576 kB");
    assert_eq!(
        guest_resident_bytes(&false_pmem, 256).unwrap(),
        128 * 1024 * 1024
    );
}

#[test]
fn ambiguous_missing_or_malformed_ram_is_an_error_not_zero_or_process_rss() {
    for text in [
        String::new(),
        SYNTHETIC.replace(" nr ", " "),
        SYNTHETIC.replace("Rss:               98304 kB\n", ""),
        SYNTHETIC.replace("98304 kB", "not-a-number kB"),
        SYNTHETIC.replace("98304 kB", "98304 MB"),
        SYNTHETIC.replace("98304 kB", "200000 kB"),
        SYNTHETIC.replace("Size:             131072 kB", "Size:             131071 kB"),
        SYNTHETIC.replace("me ac sd", "me nr sd"),
    ] {
        assert!(guest_resident_bytes(&text, 256).is_err(), "{text}");
    }
    assert!(guest_resident_bytes(SYNTHETIC, 255).is_err());
    assert!(guest_resident_bytes(SYNTHETIC, u64::MAX).is_err());
    let empty_ram = SYNTHETIC
        .replace("98304 kB", "0 kB")
        .replace("32768 kB", "0 kB");
    assert_eq!(guest_resident_bytes(&empty_ram, 256).unwrap(), 0);
}

#[test]
fn pidfd_and_proc_directory_remain_pinned_after_process_exit() {
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let pin = Process::pin(child.id()).unwrap();
    assert!(!pin.smaps().unwrap().is_empty());
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(pin.alive().is_err());
    assert!(pin.smaps().is_err());
}

/// The lines `/proc/<pid>/maps` would hold for the captured process.
fn captured_maps() -> String {
    CAPTURED
        .lines()
        .filter(|line| {
            let first = line.split_whitespace().next().unwrap();
            mapping_range(first).unwrap().is_some()
        })
        .map(|line| format!("{line}\n"))
        .collect()
}

#[test]
fn captured_guest_ram_is_all_anonymous_memory_outside_the_vmm_mappings() {
    let ram = guest_ram(CAPTURED, 3072).unwrap();
    let others = counted::vmm_mappings(&captured_maps(), &ram.ranges).unwrap();
    // The counters add up anonymous pages over the whole process, so the
    // figure is right only if every anonymous page outside guest RAM lies in
    // a mapping that the cheap reading goes through.
    let mut current = 0..0;
    let (mut total, mut vmm) = (0, 0);
    for line in CAPTURED.lines() {
        if let Some(range) = mapping_range(line.split_whitespace().next().unwrap()).unwrap() {
            current = range;
        } else if let Some(value) = line.strip_prefix("Anonymous:") {
            let bytes = kib_field(value).unwrap();
            total += bytes;
            if others.contains(&current) {
                vmm += bytes;
            }
        }
    }
    assert!(vmm > 0);
    assert_eq!(total - vmm, ram.resident_bytes);
    assert_eq!(ram.resident_bytes, 782_636 * 1024);
}

#[test]
fn changed_guest_ram_mappings_need_a_full_reading_again() {
    let maps = captured_maps();
    let guest = guest_ram(CAPTURED, 3072).unwrap().ranges;
    assert!(counted::vmm_mappings(&maps, &guest).is_some());
    let header = "71a765000000-71a825000000 rw-p 00000000 00:00 0 ";
    assert_eq!(maps.matches(header).count(), 1);
    for replacement in [
        // Gone, protected, shared, backed by a file, named, or split.
        "",
        "71a765000000-71a825000000 ---p 00000000 00:00 0 ",
        "71a765000000-71a825000000 rw-s 00000000 00:00 0 ",
        "71a765000000-71a825000000 rw-p 00000000 09:05 7 /ram",
        "71a765000000-71a825000000 rw-p 00000000 00:00 0 [heap]",
        "71a765000000-71a765001000 rw-p 00000000 00:00 0 \n71a765001000-71a825000000 rw-p 00000000 00:00 0 ",
    ] {
        let changed = maps.replace(header, replacement);
        assert!(
            counted::vmm_mappings(&changed.replace("\n\n", "\n"), &guest).is_none(),
            "{replacement:?}"
        );
    }
    // A VMM with far more private memory of its own than Firecracker has.
    let large = format!("{maps}100000000-140000000 rw-p 00000000 00:00 0 \n");
    assert!(counted::vmm_mappings(&large, &guest).is_none());
    assert!(counted::vmm_mappings(&maps, &[]).is_none());
    assert!(counted::vmm_mappings("garbage", &guest).is_none());
}

#[test]
fn only_kernels_with_exact_counters_are_trusted() {
    for (release, exact) in [
        ("6.18.58", true),
        ("6.17.0-14-generic", true),
        ("7.0-rc2", true),
        ("6.16.9", false),
        ("5.19.0", false),
        ("6", false),
        ("", false),
    ] {
        assert_eq!(counted::kernel_counts_exactly(release), exact, "{release}");
    }
}

const HOLDER_MIB: usize = 64;

/// Not a test by itself: the process `counted_guest_ram_equals_smaps` runs and
/// measures. It lays out memory like a VMM does and touches more guest RAM
/// each time it is sent a line.
#[test]
fn guest_ram_holder() {
    if std::env::var_os("MOTOR_GUEST_RAM_HOLDER").is_none() {
        return;
    }
    let page = 4096;
    let map = |length: usize, flags: i32, fd: i32| -> &'static mut [u8] {
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | flags,
                fd,
                0,
            )
        };
        assert_ne!(at, libc::MAP_FAILED);
        unsafe { std::slice::from_raw_parts_mut(at.cast(), length) }
    };
    let ram = map(
        HOLDER_MIB << 20,
        libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
        -1,
    );
    // Memory that is not guest RAM: written and only-read anonymous pages, and
    // both kinds of page of a privately mapped file.
    let heap = map(4 << 20, libc::MAP_ANONYMOUS, -1);
    heap[..1 << 20].fill(1);
    let exe = File::open("/proc/self/exe").unwrap();
    let file = map(1 << 20, 0, exe.as_raw_fd());
    file[..page * 8].fill(1);
    let mut read = 0u64;
    for bytes in [&heap[2 << 20..], &file[page * 8..], &ram[60 << 20..]] {
        for byte in bytes.iter().step_by(page) {
            read += u64::from(unsafe { std::ptr::read_volatile(byte) });
        }
    }
    let mut touched = 0;
    for step in [300, 5000, 10] {
        for byte in ram[touched * page..(touched + step) * page]
            .iter_mut()
            .step_by(page)
        {
            *byte = 1;
        }
        touched += step;
        eprintln!("holding {touched} ({read})");
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).unwrap() == 0 {
            return;
        }
    }
}

#[test]
fn counted_guest_ram_equals_smaps() {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "linux::job::memory::tests::guest_ram_holder"])
        .arg("--nocapture")
        .env("MOTOR_GUEST_RAM_HOLDER", "1")
        // Further glibc arenas are reserved the way guest RAM is.
        .env("MALLOC_ARENA_MAX", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stderr.take().unwrap()).lines();
    let process = Process::pin(child.id()).unwrap();
    // The holder exits by itself after the last reading below.
    assert!(process.started().unwrap() > 0);
    let mut layout = None;
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let exact = counted::kernel_counts_exactly(&release);
    for touched in [300u64, 5300, 5310] {
        loop {
            let line = output.next().expect("holder exited early").unwrap();
            if line.starts_with(&format!("holding {touched} ")) {
                break;
            }
        }
        let ram = guest_ram(&process.smaps().unwrap(), HOLDER_MIB as u64).unwrap();
        // Huge pages can make more resident than was touched.
        assert!(ram.resident_bytes >= touched * 4096);
        // Later readings use the mappings the first one found, as the helper does.
        let ranges = layout.get_or_insert(ram.ranges);
        assert_eq!(
            process.counted_guest_ram(ranges).unwrap(),
            exact.then_some(ram.resident_bytes),
            "kernel {release}"
        );
        let half = ranges[0].start..ranges[0].start + (32 << 20);
        assert_eq!(
            process
                .counted_guest_ram(std::slice::from_ref(&half))
                .unwrap(),
            None
        );
        input.write_all(b"more\n").unwrap();
    }
    child.wait().unwrap();
    assert!(process.counted_guest_ram(&layout.unwrap()).is_err());
}

/// Run with `--run-ignored only --no-capture` to compare both readings on a
/// process with `MOTOR_GUEST_GIB` (default 8) GiB resident in 4 KiB pages.
#[test]
#[ignore = "measurement"]
fn guest_ram_reading_cost() {
    let gib: usize = std::env::var("MOTOR_GUEST_GIB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8);
    let length = gib << 30;
    let ram = unsafe {
        let at = libc::mmap(
            std::ptr::null_mut(),
            length,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        );
        assert_ne!(at, libc::MAP_FAILED);
        libc::madvise(at, length, libc::MADV_NOHUGEPAGE);
        std::slice::from_raw_parts_mut(at.cast::<u8>(), length)
    };
    ram.iter_mut().step_by(4096).for_each(|byte| *byte = 1);
    let start = ram.as_ptr() as u64;
    let guest = start..start + length as u64;
    let process = Process::pin(std::process::id()).unwrap();
    for _ in 0..3 {
        let began = std::time::Instant::now();
        let text = process.smaps().unwrap();
        let full = began.elapsed();
        let began = std::time::Instant::now();
        let counted = process
            .counted_guest_ram(std::slice::from_ref(&guest))
            .unwrap();
        let cheap = began.elapsed();
        println!(
            "{gib} GiB resident: smaps ({} bytes of text) {full:?}, counters {cheap:?}, result {counted:?}",
            text.len()
        );
    }
}

#[test]
fn api_socket_refuses_symlinks_and_wrong_owner_and_patches_only_the_pinned_socket() {
    let scratch = cortexkit_test_support::ScratchDir::new("balloon-api-socket");
    let root = scratch.path();
    let listener = UnixListener::bind(root.join("real.sock")).unwrap();
    symlink("real.sock", root.join("api.sock")).unwrap();
    assert!(api_socket(root, unsafe { libc::geteuid() }, deadline()).is_err());
    std::fs::remove_file(root.join("api.sock")).unwrap();
    std::fs::rename(root.join("real.sock"), root.join("api.sock")).unwrap();
    assert!(api_socket(root, unsafe { libc::geteuid() } + 1, deadline()).is_err());
    let mut stream = api_socket(root, unsafe { libc::geteuid() }, deadline()).unwrap();
    std::fs::rename(root.join("api.sock"), root.join("old.sock")).unwrap();
    let replacement = UnixListener::bind(root.join("api.sock")).unwrap();
    replacement.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let (mut connection, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(connection.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "PATCH /balloon HTTP/1.1\r\n");
        let mut length = 0;
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length:") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"amount_mib":37})
        );
        connection
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .unwrap();
    });
    patch_balloon(&mut stream, 37, deadline()).unwrap();
    server.join().unwrap();
    assert!(replacement.accept().is_err());
}

fn patch_with_response(response: Vec<u8>, amount_mib: u64) -> Result<()> {
    let (mut client, mut server) = UnixStream::pair().unwrap();
    let worker = std::thread::spawn(move || {
        let mut reader = BufReader::new(server.try_clone().unwrap());
        let mut line = String::new();
        let mut length = 0;
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length:") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
        let mut request = vec![0; length];
        reader.read_exact(&mut request).unwrap();
        server.write_all(&response).unwrap();
    });
    let result = patch_balloon(&mut client, amount_mib, deadline());
    worker.join().unwrap();
    result
}

#[test]
fn rejected_patch_reports_status_amount_and_fault() {
    let response = b"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\n\r\n{\"fault_message\":\"invalid balloon target\"}".to_vec();
    let error = patch_with_response(response, 37).unwrap_err().to_string();
    assert!(error.contains("status=400"), "{error}");
    assert!(error.contains("amount_mib=37"), "{error}");
    assert!(error.contains("invalid balloon target"), "{error}");
}

#[test]
fn rejected_patch_sanitizes_and_limits_fault_and_rejects_invalid_body() {
    let fault = format!("start\n{}END", "é".repeat(205));
    let mut response = b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec();
    response.extend_from_slice(
        serde_json::to_string(&json!({"fault_message": fault}))
            .unwrap()
            .as_bytes(),
    );
    let error = patch_with_response(response, 8).unwrap_err().to_string();
    assert!(
        error.ends_with(&format!("start {}", "é".repeat(194))),
        "{error}"
    );
    assert!(!error.chars().any(char::is_control), "{error:?}");

    let mut response = b"HTTP/1.1 500 Internal Server Error\r\n\r\n".to_vec();
    response.extend_from_slice(&[0xff; 5000]);
    let error = patch_with_response(response, 9).unwrap_err().to_string();
    assert!(error.contains("status=500"), "{error}");
    assert!(error.contains("could not parse response body"), "{error}");
}

#[test]
fn rejected_patch_reports_unreadable_body_with_status() {
    let response = b"HTTP/1.1 400 Bad Request\r\nX-Incomplete: header".to_vec();
    let error = patch_with_response(response, 4).unwrap_err().to_string();
    assert!(error.contains("status=400"), "{error}");
    assert!(error.contains("could not read response headers"), "{error}");
}

fn deadline() -> std::time::Instant {
    std::time::Instant::now() + API_DEADLINE
}
