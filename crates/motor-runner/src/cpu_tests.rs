use super::*;
use cortexkit_test_support::ScratchDir;

fn topology() -> CpuTopology {
    CpuTopology::new((0..4).map(|cpu| vec![cpu, cpu + 4]).collect()).unwrap()
}

#[test]
fn topology_reads_online_siblings_and_reserves_cpu_zero_core() {
    let scratch = ScratchDir::new("motor-cpu-topology");
    std::fs::write(scratch.join("online"), "0-3,8-10\n").unwrap();
    for cpu in [0, 1, 2, 3, 8, 9, 10] {
        let root = scratch.join(format!("cpu{cpu}/topology"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("thread_siblings_list"),
            format!("{},{}\n", cpu % 8, cpu % 8 + 8),
        )
        .unwrap();
    }
    let topology = CpuTopology::from_sysfs(scratch.path()).unwrap();
    assert_eq!(topology.capacity(), 5);
    assert_eq!(topology.place(5, std::iter::empty()), [1, 2, 3, 9, 10]);
    assert!(parse_list("3-1").is_err());
    assert!(parse_list("").is_err());
    assert!(CpuTopology::new(vec![vec![0, 1], vec![1, 2]]).is_err());
}

#[test]
fn even_claims_use_whole_pairs_without_overlap_while_free() {
    let topology = topology();
    let first = topology.place(2, std::iter::empty());
    assert_eq!(first, [1, 5]);
    let second = topology.place(2, std::iter::once(first.as_slice()));
    assert_eq!(second, [2, 6]);
    let third = topology.place(2, [first.as_slice(), second.as_slice()].into_iter());
    assert_eq!(third, [3, 7]);
    assert_eq!(topology.capacity(), 6);
}

#[test]
fn odd_claims_prefer_an_already_split_pair() {
    let topology = topology();
    let first = topology.place(1, std::iter::empty());
    assert_eq!(first, [1]);
    assert_eq!(
        topology.place(3, std::iter::once(first.as_slice())),
        [2, 5, 6]
    );
    assert_eq!(topology.place(1, std::iter::once(first.as_slice())), [5]);
}

#[test]
fn fragmented_even_claim_uses_free_threads_before_overlap() {
    let topology = topology();
    assert_eq!(
        topology.place(2, std::iter::once([1, 2, 3].as_slice())),
        [5, 6]
    );
}

#[test]
fn overlap_uses_least_claimed_cpus_only_after_free_cpus() {
    let topology = topology();
    let all = [1, 2, 3, 5, 6, 7];
    let busy_pair = [1, 5];
    assert_eq!(
        topology.place(2, [all.as_slice(), busy_pair.as_slice()].into_iter()),
        [2, 6]
    );
    // Exhaust the five free CPUs before the single unavoidable overlap.
    assert_eq!(topology.place(6, std::iter::once([1].as_slice())), all);
    assert_eq!(format_list(&all), "1,2,3,5,6,7");
}

#[test]
fn small_hosts_keep_every_cpu_allocatable() {
    // A 2-vCPU CI runner is one core with two threads: reserving it would
    // leave no CPU for any job.
    let one_core = CpuTopology::new(vec![vec![0, 1]]).unwrap();
    assert_eq!(one_core.capacity(), 2);
    assert_eq!(one_core.place(2, std::iter::empty()), [0, 1]);
    let three_cores = CpuTopology::new((0..3).map(|cpu| vec![cpu, cpu + 3]).collect()).unwrap();
    assert_eq!(three_cores.capacity(), 6);
    // From four cores up, the core holding CPU 0 is left for daemon setup.
    let build_server = CpuTopology::new((0..16).map(|cpu| vec![cpu, cpu + 16]).collect()).unwrap();
    assert_eq!(build_server.capacity(), 30);
    assert!(!build_server.place(30, std::iter::empty()).contains(&0));
}

#[test]
fn explicit_single_job_sandbox_uses_all_eight_vcpus() {
    for cores in [
        (0..8).map(|cpu| vec![cpu]).collect(),
        (0..4).map(|cpu| vec![cpu, cpu + 4]).collect(),
    ] {
        let default = CpuTopology::new(cores).unwrap();
        assert!(default.capacity() < 8);
        let sandbox = default.without_daemon_reservation();
        assert_eq!(sandbox.capacity(), 8);
        for request in 1..=8 {
            assert_eq!(
                sandbox.place(request, std::iter::empty()).len(),
                request as usize
            );
        }
    }
    assert!(crate::Config::new("/unused", "main").reserve_daemon_core);
}

const LINUX_CPUS: [u32; 8] = [12, 13, 14, 15, 28, 29, 30, 31];

fn build_server() -> CpuTopology {
    CpuTopology::new((0..16).map(|cpu| vec![cpu, cpu + 16]).collect()).unwrap()
}

#[test]
fn unconfined_claim_limit_is_the_allocatable_cpu_count() {
    let topology = build_server();
    assert_eq!(topology.capacity(), 30);
    assert_eq!(topology.claim_limit(), 30);
}

#[test]
fn linux_cpu_list_confines_placement_and_admits_claims_up_to_max_weight() {
    let topology = build_server().confine(&LINUX_CPUS, 16).unwrap();
    // The listed threads are all allocatable: no daemon core is kept back.
    assert_eq!(topology.capacity(), 8);
    assert_eq!(topology.claim_limit(), 16);
    for claim in [12, 16] {
        assert_eq!(topology.place(claim, std::iter::empty()), LINUX_CPUS);
    }
    let four = topology.place(4, std::iter::empty());
    assert_eq!(four, [12, 13, 28, 29]);
    assert_eq!(
        topology.place(4, std::iter::once(four.as_slice())),
        [14, 15, 30, 31]
    );
    // A partially listed core contributes only its listed thread.
    let partial = build_server().confine(&[0, 12], 4).unwrap();
    assert_eq!(partial.capacity(), 2);
    assert_eq!(partial.place(4, std::iter::empty()), [0, 12]);
    for (cpus, limit) in [(&[][..], 16), (&[12, 32][..], 16), (&LINUX_CPUS[..], 0)] {
        assert!(
            build_server().confine(cpus, limit).is_err(),
            "{cpus:?} {limit}"
        );
    }
}
