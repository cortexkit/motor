use super::scratch;
use motor_host::helper::{
    control_read_deadline, exchange_control, read_json, write_json, Control, Helper,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};

#[test]
fn workspace_fork_rpc_parses_selected_donor_and_rejects_old_helper_or_malformed_reply() {
    let directory = scratch();
    let path = directory.path().join("fork.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let fork = motor_vm_helper::job::Fork {
        account: "account".into(),
        disk_id: "ws-new".into(),
        repository_root: "/repo".into(),
        donor_ids: vec!["ws-first".into(), "ws-second".into()],
        cache_write_job_id: Some("job".into()),
    };
    let expected = json!({"op":"fork_workspace", "fork":fork});
    let worker = std::thread::spawn(move || {
        for reply in [
            json!({"result":"workspace_forked", "donor_id":"ws-second"}),
            json!({"result":"error", "message":"unknown variant fork_workspace"}),
            json!({"result":"ok"}),
            json!({"result":"workspace_forked"}),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), expected);
            writeln!(stream, "{reply}").unwrap();
        }
    });
    let helper = Helper {
        socket: path,
        storage: directory.path().to_owned(),
        capacity: directory.path().join("capacity.json"),
    };
    assert_eq!(helper.fork_workspace(&fork).unwrap().donor_id, "ws-second");
    for _ in 0..3 {
        assert!(helper.fork_workspace(&fork).is_err());
    }
    worker.join().unwrap();
}

#[test]
fn cache_write_admission_sends_only_raw_token_and_requires_helper_success() {
    let directory = scratch();
    let path = directory.path().join("cache-grant.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let worker = std::thread::spawn(move || {
        for reply in [
            json!({"result":"ok"}),
            json!({"result":"error","message":"token refused"}),
            json!({"result":"job"}),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                json!({"op":"admit_cache_write","token":"original.signed.token"})
            );
            writeln!(stream, "{reply}").unwrap();
        }
    });
    let helper = Helper {
        socket: path,
        storage: directory.path().to_owned(),
        capacity: directory.path().join("capacity.json"),
    };
    helper.admit_cache_write("original.signed.token").unwrap();
    for _ in 0..2 {
        let error = helper
            .admit_cache_write("original.signed.token")
            .unwrap_err();
        assert!(!format!("{error:#}").contains("original.signed.token"));
    }
    worker.join().unwrap();
}

#[test]
fn job_stop_and_adopt_readers_accept_additive_absent_status() {
    let directory = scratch();
    let path = directory.path().join("absent-helper.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let worker = std::thread::spawn(move || {
        for op in ["stop_job", "adopt_job"] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["op"], op);
            let reply = motor_vm_helper::Reply::Job {
                known: false,
                running: false,
                vmm_pid: None,
                tap_index: None,
                exit_report: None,
            };
            serde_json::to_writer(&mut stream, &reply).unwrap();
            stream.write_all(b"\n").unwrap();
        }
    });
    let helper = Helper {
        socket: path,
        storage: directory.path().to_owned(),
        capacity: directory.path().join("capacity.json"),
    };
    helper
        .stop_job("00000000-0000-7000-8000-000000000001")
        .unwrap();
    assert!(!helper
        .adopt_job("00000000-0000-7000-8000-000000000001")
        .unwrap());
    worker.join().unwrap();
}

#[test]
fn per_job_readiness_has_no_fallback_for_old_helpers_and_decodes_verified_generations() {
    let directory = scratch();
    let path = directory.path().join("ready.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let worker = std::thread::spawn(move || {
        for reply in [
            json!({"result":"error","message":"unknown variant `per_job_readiness`"}),
            json!({"result":"ok"}),
            json!({"result":"per_job_readiness","job_vms_configured":false,"workspace_disk_max_bytes":null,"published_generations":[]}),
            json!({"result":"per_job_readiness","job_vms_configured":true,"workspace_disk_max_bytes":2048,"published_generations":["gen-1"]}),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                json!({"op":"per_job_readiness"})
            );
            writeln!(stream, "{reply}").unwrap();
        }
    });
    let helper = Helper {
        socket: path,
        storage: directory.path().to_owned(),
        capacity: directory.path().join("capacity.json"),
    };
    for _ in 0..2 {
        assert!(helper
            .per_job_readiness()
            .unwrap_err()
            .to_string()
            .starts_with("helper does not support per-job readiness"));
    }
    let not_configured = helper.per_job_readiness().unwrap();
    assert!(!not_configured.job_vms_configured);
    assert_eq!(not_configured.workspace_disk_max_bytes, None);
    assert!(not_configured.published_generations.is_empty());
    let ready = helper.per_job_readiness().unwrap();
    assert!(ready.job_vms_configured);
    assert_eq!(ready.workspace_disk_max_bytes, Some(2048));
    assert_eq!(ready.published_generations, ["gen-1"]);
    worker.join().unwrap();
}

#[test]
fn fresh_attach_read_deadline_outlasts_guest_runner_readiness_wait() {
    let attach = control_read_deadline(&json!({"op":"attach_tenant"}));
    assert!(attach > std::time::Duration::from_secs(15 * 60));
    assert_eq!(attach, motor_protocol::TENANT_ATTACH_READ_DEADLINE);
    assert!(
        attach > motor_protocol::TENANT_RUNNER_READINESS_WAIT,
        "host attach read deadline {attach:?} must exceed the guest readiness wait"
    );
    assert!(
        control_read_deadline(&json!({"op":"attach_tenant","recovery_required":true})) > attach
    );
    assert!(
        control_read_deadline(&json!({"op":"attach_tenant","recovery_required":true}))
            >= std::time::Duration::from_secs(15 * 60 + 600)
    );
    assert_eq!(
        control_read_deadline(&json!({"op":"status"})),
        std::time::Duration::from_secs(30)
    );
}

#[test]
fn a_job_relay_arrives_as_one_descriptor_that_carries_the_control_exchange() {
    const JOB: &str = "00000000-0000-7000-8000-000000000001";
    let directory = scratch();
    let socket = directory.path().join("helper.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let worker = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"op":"open_job_relay","job_id":JOB,"port":54})
        );
        let (fd, mut guest) = UnixStream::pair().unwrap();
        descriptor_reply(&stream, &fd);
        assert_eq!(read_json(&mut guest).unwrap(), json!({"op":"status"}));
        write_json(&mut guest, &json!({"ok":true})).unwrap();
    });
    let helper = Helper {
        socket,
        storage: directory.path().to_owned(),
        capacity: directory.path().join("capacity.json"),
    };
    assert_eq!(
        helper.job_admin(JOB, &json!({"op":"status"})).unwrap(),
        json!({"ok":true})
    );
    worker.join().unwrap();
}

#[test]
fn delayed_guest_control_reply_succeeds_without_retry() {
    let (host, mut guest) = UnixStream::pair().unwrap();
    let peer = std::thread::spawn(move || {
        assert_eq!(read_json(&mut guest).unwrap()["op"], "attach_tenant");
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_json(&mut guest, &json!({"ok":true})).unwrap();
    });
    assert_eq!(
        exchange_control(
            host,
            "tenant",
            &json!({"op":"attach_tenant"}),
            std::time::Duration::from_secs(1)
        )
        .unwrap(),
        json!({"ok":true})
    );
    peer.join().unwrap();
}

#[test]
fn guest_control_read_deadline_names_initialization_and_header_operation() {
    let (host, mut guest) = UnixStream::pair().unwrap();
    let peer = std::thread::spawn(move || {
        read_json(&mut guest).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(150));
    });
    let error = exchange_control(
        host,
        "tenant",
        &json!({"op":"attach_tenant"}),
        std::time::Duration::from_millis(30),
    )
    .unwrap_err();
    let detail = format!("{error:#}");
    assert!(
        detail.contains("tenant initialization timed out waiting for runner readiness"),
        "{detail}"
    );
    assert!(detail.contains("operation=attach_tenant"), "{detail}");
    assert!(detail.contains("read guest JSON frame header"), "{detail}");
    peer.join().unwrap();
}

#[test]
fn unexpected_nonblocking_guest_control_is_not_mislabeled_timeout() {
    let (host, _guest) = UnixStream::pair().unwrap();
    host.set_nonblocking(true).unwrap();
    let error = exchange_control(
        host,
        "tenant",
        &json!({"op":"attach_tenant"}),
        std::time::Duration::from_secs(1),
    )
    .unwrap_err();
    let detail = format!("{error:#}");
    assert!(detail.contains("nonblocking=true"), "{detail}");
    assert!(!detail.contains("timed out waiting"), "{detail}");
}

fn descriptor_reply(stream: &UnixStream, fd: &UnixStream) {
    let bytes = b"{\"result\":\"relay\",\"fd_count\":1}\n";
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    let mut control = [0usize; 8];
    // SAFETY: the message and ancillary buffer live through sendmsg; the peer
    // receives a duplicate descriptor, so both local streams retain ownership.
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as _) as _;
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as _) as _;
        std::ptr::write(
            libc::CMSG_DATA(header).cast::<libc::c_int>(),
            fd.as_raw_fd(),
        );
        assert_eq!(
            libc::sendmsg(stream.as_raw_fd(), &message, 0),
            bytes.len() as isize
        );
    }
}
