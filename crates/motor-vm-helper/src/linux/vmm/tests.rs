use super::*;
use serde_json::json;
use std::io::BufRead;
use std::os::unix::net::UnixListener;

#[test]
fn firecracker_refusal_carries_its_fault_message() {
    let scratch = cortexkit_test_support::ScratchDir::new("api-fault");
    let listener = UnixListener::bind(scratch.join("api.sock")).unwrap();
    let thread = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\n\r\n{\"fault_message\":\"API Resource IDs can only contain alphanumeric characters and underscores.\"}")
            .unwrap();
    });
    let error = api(scratch.path(), "PUT", "/drives/x", &json!({})).unwrap_err();
    thread.join().unwrap();
    let text = error.to_string();
    assert!(text.contains("HTTP/1.1 400"), "{text}");
    assert!(
        text.contains("API Resource IDs can only contain alphanumeric characters"),
        "{text}"
    );
}

#[test]
fn connect_line_reaches_firecracker_in_one_write() {
    struct FirstReadMuxer {
        command: Vec<u8>,
        rejected: bool,
        reply: std::io::Cursor<Vec<u8>>,
    }
    impl Write for FirstReadMuxer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.rejected {
                return Err(std::io::Error::from_raw_os_error(libc::EPIPE));
            }
            // Model Firecracker reading as soon as each socket write completes,
            // rather than letting a buffered line reader hide split writes.
            self.rejected = bytes != self.command;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Read for FirstReadMuxer {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            if self.rejected {
                return Ok(0);
            }
            self.reply.read(bytes)
        }
    }
    for port in 52..=54 {
        let mut muxer = FirstReadMuxer {
            command: format!("CONNECT {port}\n").into_bytes(),
            rejected: false,
            reply: std::io::Cursor::new(b"OK 123\nFRAME".to_vec()),
        };
        relay_handshake(&mut muxer, port, |stream, byte| stream.read_exact(byte))
            .expect("Firecracker must receive the complete CONNECT command before parsing it");
        assert!(!muxer.rejected);
        let mut frame = [0; 5];
        muxer.read_exact(&mut frame).unwrap();
        assert_eq!(&frame, b"FRAME");
    }
}

#[test]
fn relay_refusals_name_peer_port_and_handshake_step() {
    let scratch = cortexkit_test_support::ScratchDir::new("relay-refusal");
    let listener = UnixListener::bind(scratch.join("vsock.sock")).unwrap();
    let thread = std::thread::spawn(move || {
        for reply in [b"NO\n".as_slice(), b"".as_slice()] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "CONNECT 52\n");
            stream.write_all(reply).unwrap();
        }
    });
    for detail in ["invalid acknowledgement", "failed to fill whole buffer"] {
        let error = connect_job_relay(scratch.path(), unsafe { libc::geteuid() }, 52)
            .unwrap_err()
            .to_string();
        assert!(error.contains(&format!("peer={}/vsock.sock", scratch.path().display())));
        assert!(error.contains("guest_port=52 step=handshake: read_CONNECT_ack:"));
        assert!(error.contains(detail), "{error}");
    }
    thread.join().unwrap();

    let (mut stream, peer) = UnixStream::pair().unwrap();
    drop(peer);
    let error = relay_handshake(&mut stream, 52, |stream, byte| stream.read_exact(byte))
        .unwrap_err()
        .to_string();
    assert!(error.starts_with("write_CONNECT: "), "{error}");
    assert!(error.contains("Broken pipe"), "{error}");
}

#[test]
fn real_relay_handshakes_only_the_three_ports_without_eating_frames() {
    let root =
        cortexkit_test_support::scratch_root().join(format!("job-relay-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let listener = UnixListener::bind(root.join("vsock.sock")).unwrap();
    let thread = std::thread::spawn(move || {
        let mut ports = vec![];
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            ports.push(line);
            stream.write_all(b"OK 123\nFRAME").unwrap();
        }
        ports
    });
    for port in [0, 51, 55, u32::MAX] {
        assert!(connect_job_relay(&root, unsafe { libc::geteuid() }, port).is_err());
    }
    for port in 52..=54 {
        let mut stream =
            UnixStream::from(connect_job_relay(&root, unsafe { libc::geteuid() }, port).unwrap());
        let mut frame = [0; 5];
        stream.read_exact(&mut frame).unwrap();
        assert_eq!(&frame, b"FRAME");
    }
    assert_eq!(
        thread.join().unwrap(),
        ["CONNECT 52\n", "CONNECT 53\n", "CONNECT 54\n"]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn relay_pins_socket_inode_and_refuses_symlink_or_wrong_owner_without_connecting() {
    use std::os::unix::fs::symlink;
    let scratch = cortexkit_test_support::ScratchDir::new("relay-pinned-socket");
    let dir = File::open(scratch.path()).unwrap();
    let alias = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    let target = alias.join("target.sock");
    let listener = UnixListener::bind(&target).unwrap();
    listener.set_nonblocking(true).unwrap();
    symlink(&target, alias.join("vsock.sock")).unwrap();
    let uid = unsafe { libc::geteuid() };
    assert!(connect_job_relay(scratch.path(), uid, 52).is_err());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    std::fs::remove_file(alias.join("vsock.sock")).unwrap();
    std::fs::rename(&target, alias.join("vsock.sock")).unwrap();
    assert!(connect_job_relay(scratch.path(), uid + 1, 52).is_err());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
