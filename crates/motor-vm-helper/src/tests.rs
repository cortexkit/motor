use super::*;

#[test]
fn job_network_allocation_is_helper_selected_and_ack_egress_is_optional_and_strict() {
    let job = serde_json::json!({"op":"start_job", "job_id":"00000000-0000-7000-8000-000000000001", "account":"a", "workspace_disk_id":"d", "image_generation_id":"g", "vcpus":1, "memory_mib":1024});
    assert!(serde_json::from_value::<Request>(job.clone()).is_ok());
    let mut caller_selected = job;
    caller_selected["tap_index"] = 17.into();
    assert!(serde_json::from_value::<Request>(caller_selected).is_err());
    let mut ack = serde_json::json!({"op":"ack_job_exit", "job_id":"00000000-0000-7000-8000-000000000001", "oom_kill":0, "egress_bytes":1234});
    assert!(matches!(
        serde_json::from_value::<Request>(ack.clone()).unwrap(),
        Request::AckJobExit {
            egress_bytes: Some(1234),
            ..
        }
    ));
    ack["future_field"] = true.into();
    assert!(serde_json::from_value::<Request>(ack).is_err());
}

const JOB: &str = "00000000-0000-7000-8000-000000000001";
#[derive(Default)]
struct Fake {
    job_vms_configured: bool,
    job_running: bool,
    fail_reconcile: bool,
    calls: Vec<&'static str>,
}
impl Machine for Fake {
    fn job_vms_configured(&self) -> bool {
        self.job_vms_configured
    }
    fn job_slice_memory_max_bytes(&self) -> Option<u64> {
        self.job_vms_configured.then_some(8192)
    }
    fn workspace_disk_max_bytes(&self) -> Option<u64> {
        self.job_vms_configured.then_some(4096)
    }
    fn images(&mut self, op: images::Operation) -> Result<Response> {
        match op {
            images::Operation::Readiness {
                job_vms_configured,
                memory_max_bytes,
                workspace_disk_max_bytes,
            } => {
                assert_eq!(memory_max_bytes, job_vms_configured.then_some(8192));
                self.calls.push("per_job_readiness");
                Ok(Response::new(Reply::PerJobReadiness {
                    job_vms_configured,
                    workspace_disk_max_bytes,
                    published_generations: if job_vms_configured {
                        vec!["gen-1".into()]
                    } else {
                        vec![]
                    },
                }))
            }
            _ => Err(Error("unexpected image operation".into())),
        }
    }
    fn reconcile(&mut self) -> Result<()> {
        self.calls.push("reconcile");
        if self.fail_reconcile {
            return Err(Error("reconcile failed".into()));
        }
        Ok(())
    }
    fn job(&mut self, op: job::Operation, _: Peer) -> Result<Response> {
        match op {
            job::Operation::Start(_) => self.job_running = true,
            job::Operation::Stop(_) => self.job_running = false,
            job::Operation::Exits => {
                self.calls.push("job_exits");
                return Ok(Response::new(Reply::JobExits { exits: vec![] }));
            }
            job::Operation::AckExit(_) => {
                self.calls.push("ack_job_exit");
                return Ok(Response::new(Reply::Ok));
            }
            _ => {}
        }
        Ok(Response::new(Reply::Job {
            known: true,
            running: self.job_running,
            vmm_pid: None,
            exit_report: None,
            tap_index: None,
        }))
    }
}

#[test]
fn job_vm_survives_connection_loss_and_is_adopted_on_another_connection() {
    let (mut helper, connection, other) = fixture();
    let start = serde_json::json!({"op":"start_job", "job_id":JOB, "account":"a",
        "workspace_disk_id":"workspace-1", "image_generation_id":"gen-1", "vcpus":7,
        "memory_mib":1536, "burst_mib":512});
    assert!(matches!(
        request(&mut helper, connection, start).unwrap().reply,
        Reply::Job { running: true, .. }
    ));
    helper.disconnect(connection);
    assert!(matches!(
        request(
            &mut helper,
            other,
            serde_json::json!({"op":"adopt_job", "job_id":JOB})
        )
        .unwrap()
        .reply,
        Reply::Job { running: true, .. }
    ));
    assert_eq!(helper.machine.calls, ["reconcile"]);
}

#[test]
fn job_exit_requests_require_authorised_connections_and_strict_messages() {
    let (mut helper, connection, _) = fixture();
    for message in [
        serde_json::json!({"op":"job_exits"}),
        serde_json::json!({"op":"ack_job_exit", "job_id":JOB, "oom_kill":3}),
    ] {
        assert!(request(&mut helper, 99, message.clone()).is_err());
        request(&mut helper, connection, message.clone()).unwrap();
        let mut extra = message;
        extra["path"] = serde_json::json!("/etc/shadow");
        assert!(serde_json::from_value::<Request>(extra).is_err());
    }
    assert!(request(
        &mut helper,
        connection,
        serde_json::json!({"op":"ack_job_exit", "job_id":"../other", "oom_kill":3})
    )
    .is_err());
    assert_eq!(
        helper.machine.calls,
        ["reconcile", "job_exits", "ack_job_exit"]
    );
}

#[test]
fn job_vm_invalid_identity_or_paths_never_reach_machine() {
    let (mut helper, connection, _) = fixture();
    let start = serde_json::json!({"op":"start_job", "job_id":JOB, "account":"a",
        "workspace_disk_id":"../a", "image_generation_id":"gen-1", "vcpus":7,
        "memory_mib":1536});
    assert!(request(&mut helper, connection, start.clone()).is_err());
    let mut extra = start;
    extra["workspace_disk_id"] = serde_json::json!("workspace-1");
    extra["rootfs"] = serde_json::json!("/etc/shadow");
    assert!(serde_json::from_value::<Request>(extra).is_err());
    assert!(!helper.machine.job_running);
}

#[test]
fn job_vm_settings_require_a_separate_uid_range_and_a_slice_ceiling() {
    let mut config: config::Config =
        serde_json::from_str(include_str!("../fixtures/helper.json")).unwrap();
    config.job_vms = Some(config::JobVms {
        workspace_disk_max_bytes: Some(1073741824),
        fixed_path_repositories: Default::default(),
        uid_base: 500000,
        uid_count: 128,
        memory_max_bytes: 1073741824,
    });
    config.validate_resources().unwrap();
    for (base, count, ceiling) in [
        (500000, 128, 0),
        (500000, 128, 1),
        (500000, 0, 1073741824),
        (400000, 128, 1073741824),
        (u32::MAX, 2, 1073741824),
    ] {
        config.job_vms = Some(config::JobVms {
            workspace_disk_max_bytes: Some(1073741824),
            fixed_path_repositories: Default::default(),
            uid_base: base,
            uid_count: count,
            memory_max_bytes: ceiling,
        });
        assert!(config.validate_resources().is_err());
    }
}
#[cfg(target_os = "linux")]
fn fixed_path_boot_config(roots: &[&str]) -> config::Config {
    let mut config: config::Config =
        serde_json::from_str(include_str!("../fixtures/helper.json")).unwrap();
    config.job_vms = Some(config::JobVms {
        workspace_disk_max_bytes: Some(u64::MAX - 511),
        fixed_path_repositories: std::collections::BTreeMap::from([(
            "acct:01JTESTACCT00000000000000N".into(),
            roots.iter().map(|root| (*root).into()).collect(),
        )]),
        uid_base: 500000,
        uid_count: 128,
        memory_max_bytes: 1073741824,
    });
    config
}

#[cfg(target_os = "linux")]
#[test]
fn fixed_path_boot_validation_refuses_three_long_roots_and_names_account() {
    let config = fixed_path_boot_config(&[
        "/Users/example-usr/Work/Projects/CortexKit/motor",
        "/Users/example-usr/Work/Projects/CortexKit/aft",
        "/Users/example-usr/Work/Projects/CortexKit/broca",
    ]);
    for error in [
        config.validate_resources().unwrap_err(),
        config.validate().unwrap_err(),
    ] {
        assert!(error.0.contains("acct:01JTESTACCT00000000000000N"));
        assert!(error.0.contains("1638 bytes"), "{error}");
        assert!(error.0.contains("1536-byte command-line budget"), "{error}");
        assert!(error.0.contains("'*' or fewer roots"), "{error}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn fixed_path_boot_validation_measures_lists_larger_than_the_runner_argument_limit() {
    let root = format!("/{}", "x".repeat(17 * 1024));
    let error = fixed_path_boot_config(&[&root]).validate().unwrap_err();
    assert!(error.0.contains("acct:01JTESTACCT00000000000000N"));
    assert!(error.0.contains("job VM boot arguments are"), "{error}");
    assert!(error.0.contains("1536-byte command-line budget"), "{error}");
    assert!(error.0.contains("'*' or fewer roots"), "{error}");
}

#[cfg(target_os = "linux")]
#[test]
fn fixed_path_boot_validation_accepts_two_long_roots() {
    fixed_path_boot_config(&[
        "/Users/example-usr/Work/Projects/CortexKit/motor",
        "/Users/example-usr/Work/Projects/CortexKit/aft",
    ])
    .validate()
    .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn fixed_path_boot_validation_accepts_whole_account_wildcard() {
    fixed_path_boot_config(&["*"]).validate().unwrap();
}

fn fixture() -> (Helper<Fake>, u64, u64) {
    let mut h = Helper::new(Fake::default(), vec![1000]).unwrap();
    let a = h
        .connect(Peer {
            uid: 1000,
            gid: 1000,
        })
        .unwrap();
    let b = h
        .connect(Peer {
            uid: 1000,
            gid: 1000,
        })
        .unwrap();
    (h, a, b)
}
fn request(h: &mut Helper<Fake>, c: u64, s: serde_json::Value) -> Result<Response> {
    h.handle(c, serde_json::from_value(s).unwrap())
}

#[test]
fn per_job_readiness_is_authorized_and_uses_helper_configuration() {
    let (mut helper, connection, _) = fixture();
    let value = serde_json::json!({"op":"per_job_readiness"});
    assert!(request(&mut helper, u64::MAX, value.clone()).is_err());
    assert!(!helper.machine.calls.contains(&"per_job_readiness"));
    for configured in [false, true] {
        helper.machine.job_vms_configured = configured;
        let reply = request(&mut helper, connection, value.clone()).unwrap();
        let Reply::PerJobReadiness {
            job_vms_configured,
            workspace_disk_max_bytes,
            published_generations,
        } = reply.reply
        else {
            panic!("wrong readiness reply");
        };
        assert_eq!(job_vms_configured, configured);
        assert_eq!(workspace_disk_max_bytes, configured.then_some(4096));
        assert_eq!(
            published_generations,
            if configured { vec!["gen-1"] } else { vec![] }
        );
    }
    assert!(serde_json::from_value::<Request>(
        serde_json::json!({"op":"per_job_readiness","job_vms_configured":true})
    )
    .is_err());
    helper.connections.stop();
    assert!(request(&mut helper, connection, value).is_err());
}
#[test]
fn unauthorised_peer_uid_is_refused_before_operations() {
    let (mut h, _, _) = fixture();
    assert!(h
        .connect(Peer {
            uid: 200000,
            gid: 1000
        })
        .is_err());
    assert!(request(&mut h, 99, serde_json::json!({"op":"job_exits"})).is_err());
    assert_eq!(h.machine.calls, ["reconcile"]);
}
#[test]
fn unknown_operation_paths_argv_and_extra_fields_are_refused() {
    for json in [
        serde_json::json!({"op":"exec"}),
        serde_json::json!({"op":"adopt_job","job_id":JOB,"path":"/etc/shadow"}),
        serde_json::json!({"op":"stop_job","job_id":JOB,"argv":["sh"]}),
    ] {
        assert!(serde_json::from_value::<Request>(json).is_err());
    }
}
#[test]
fn reconcile_failure_prevents_helper_construction() {
    assert!(Helper::new(
        Fake {
            fail_reconcile: true,
            ..Fake::default()
        },
        vec![1000]
    )
    .is_err());
}
#[test]
fn service_stop_signals_only_the_helper() {
    // With mixed, systemd sends SIGTERM to the helper alone, so a tool it is
    // running for a request can finish, and kills only what is left once the
    // helper has exited.
    let unit = include_str!("../systemd/motor-vm-helper.service");
    assert!(unit.lines().any(|l| l == "KillMode=mixed"));
    assert!(!unit.lines().any(|l| l.starts_with("SendSIGKILL=")));
    assert!(!unit.lines().any(|l| l.starts_with("ExecStop=")));
}

#[test]
fn storage_mount_keeps_vm_reads_below_root_owned_ancestors() {
    let mount = include_str!("../systemd/motor-vm-storage.mount");
    for setting in [
        "What=/srv/build/vm",
        "Where=/var/lib/motor-vm",
        "Type=none",
        "Options=bind",
        "WantedBy=local-fs.target",
    ] {
        assert!(mount.lines().any(|line| line == setting), "{setting}");
    }
    let service = include_str!("../systemd/motor-vm-helper.service");
    assert!(service
        .lines()
        .any(|line| line == "RequiresMountsFor=/var/lib/motor-vm"));
    #[cfg(target_os = "linux")]
    assert_eq!(crate::linux::BUILD_ROOT, "/var/lib/motor-vm");
}

#[test]
fn storage_companion_stops_propagation_before_helper_start() {
    let mount = include_str!("../systemd/motor-vm-storage.mount");
    assert!(mount
        .lines()
        .any(|line| line == "Wants=motor-vm-storage-private.service"));
    let private = include_str!("../systemd/motor-vm-storage-private.service");
    for setting in [
        "After=var-lib-motor\\x2dvm.mount",
        "BindsTo=var-lib-motor\\x2dvm.mount",
        "ExecStart=/usr/bin/mount --make-rprivate /var/lib/motor-vm",
        "RemainAfterExit=yes",
    ] {
        assert!(private.lines().any(|line| line == setting), "{setting}");
    }
    let helper = include_str!("../systemd/motor-vm-helper.service");
    assert!(helper
        .lines()
        .any(|line| line == "Requires=motor-vm-storage-private.service"));
}

#[test]
fn config_requires_safe_explicit_network_before_egress_not_cleanup() {
    let value: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/helper.json")).unwrap();
    for missing in ["uplink", "public_ipv4"] {
        let mut broken = value.clone();
        broken.as_object_mut().unwrap().remove(missing);
        let config: crate::config::Config = serde_json::from_value(broken).unwrap();
        config.validate_resources().unwrap();
        assert!(config.validate_network().is_err());
    }
    for uplink in [
        "",
        "lo",
        "any",
        "..",
        "-eno1",
        ".eno1",
        "_eno1",
        "eno1:0",
        "eno/1",
        "en o1",
        "eno\t1",
        "enö1",
        "mtap*",
        "eno1\";accept",
        "0123456789012345",
    ] {
        let mut broken = value.clone();
        broken["uplink"] = uplink.into();
        let config: crate::config::Config = serde_json::from_value(broken).unwrap();
        config.validate_resources().unwrap();
        assert!(config.validate().unwrap_err().0.contains("uplink"));
    }
    for ip in ["10.0.0.1", "127.0.0.1", "224.0.0.1", "192.0.2.1"] {
        let mut broken = value.clone();
        broken["public_ipv4"] = ip.into();
        let config: crate::config::Config = serde_json::from_value(broken).unwrap();
        assert!(config.validate().unwrap_err().0.contains("uplink"));
    }
}

#[test]
fn config_refuses_root_or_missing_callers_and_relative_paths() {
    let original: crate::config::Config =
        serde_json::from_str(include_str!("../fixtures/helper.json")).unwrap();
    original.validate().unwrap();
    let mut config = original.clone();
    config.allowed_uids.push(0);
    assert!(config.validate().is_err());
    let mut config = original.clone();
    config.allowed_uids.clear();
    assert!(config.validate().is_err());
    let mut config = original;
    config.firecracker = "relative".into();
    assert!(config.validate().is_err());
}

#[test]
fn settings_only_older_versions_used_are_accepted_and_optional() {
    let mut installed: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/helper.json")).unwrap();
    let config: config::Config = serde_json::from_value(installed.clone()).unwrap();
    config.validate().unwrap();
    let fields = [
        "uid_base",
        "job_account_range",
        "slots",
        "loader",
        "job_snapshot",
        "scan_snapshot",
        "hugepages_per_slot",
        "agent_port",
        "proxy_port",
        "proxy_for_jobs",
    ];
    assert_eq!(config.deprecated_fields(), fields);
    for field in fields {
        installed.as_object_mut().unwrap().remove(field);
    }
    let config: config::Config = serde_json::from_value(installed.clone()).unwrap();
    config.validate().unwrap();
    assert!(config.deprecated_fields().is_empty());
    installed["unknown_setting"] = true.into();
    assert!(serde_json::from_value::<config::Config>(installed).is_err());
}
