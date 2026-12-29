use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    process::Command,
    thread,
    time::Instant,
};

use super::*;

#[test]
fn stopped_read_still_charges_delivered_bytes_without_writing() {
    use std::{
        io,
        sync::atomic::{AtomicBool, Ordering::SeqCst},
    };

    struct StopOnRead<'a>(&'a AtomicBool);
    impl Read for StopOnRead<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            buf.copy_from_slice(b"ab");
            self.0.store(true, SeqCst);
            Ok(buf.len())
        }
    }

    let stopped = AtomicBool::new(false);
    let stop = || {
        if stopped.load(SeqCst) {
            Err(io::ErrorKind::Interrupted.into())
        } else {
            Ok(())
        }
    };
    let control = Control::new(&stop, Instant::now() + MAX_WAIT);
    let budget = Budget::new(2);
    let mut output = Vec::new();
    assert_eq!(
        copy(
            &control,
            &budget,
            Body(StopOnRead(&stopped)),
            Duration::from_secs(1),
            2,
            &mut output,
        ),
        Err(Problem::Stopped)
    );
    assert!(output.is_empty());
    assert_eq!(budget.check_start(), Err(Problem::DownloadLimit));
}

#[test]
fn exact_fit_probes_eof_despite_rejected_admission() {
    use std::io;

    struct ExactFit<'a> {
        budget: &'a Budget,
        delivered: bool,
        probed: bool,
    }
    impl Read for ExactFit<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.delivered {
                assert_eq!(buf.len(), 1);
                assert_eq!(self.budget.check_start(), Err(Problem::DownloadLimit));
                self.probed = true;
                Ok(0)
            } else {
                buf.copy_from_slice(b"ab");
                self.delivered = true;
                Ok(buf.len())
            }
        }
    }

    struct Output<W>(W);
    impl<W: FnMut(&[u8]) -> io::Result<usize>> Write for Output<W> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            (self.0)(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let control = Control::new(&|| Ok(()), Instant::now() + MAX_WAIT);
    for refuse_before_probe in [true, false] {
        let budget = Budget::new(2);
        let mut response = ExactFit {
            budget: &budget,
            delivered: false,
            probed: false,
        };
        let mut output = Vec::new();
        let write = |bytes: &[u8]| {
            if refuse_before_probe {
                assert_eq!(budget.check_start(), Err(Problem::DownloadLimit));
            }
            output.write(bytes)
        };
        assert_eq!(
            copy(
                &control,
                &budget,
                Body(&mut response),
                Duration::from_secs(1),
                2,
                &mut Output(write),
            ),
            Ok(())
        );
        assert!(response.probed);
        assert_eq!(output, b"ab");
        assert_eq!(budget.cutoff(), Some(Problem::DownloadLimit));
    }
}

struct Body<R>(R);

impl<R: Read> Read for Body<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl<R: Read> Response for Body<R> {
    fn status(&self) -> StatusCode {
        StatusCode::OK
    }

    fn location(&self) -> Option<&str> {
        None
    }

    fn content_length(&self) -> Option<u64> {
        None
    }
}

#[test]
fn successful_transport_resets_the_three_failure_streak() {
    let budget = Budget::new(1);
    for (result, expected) in [
        (Err(Problem::Transport), None),
        (Err(Problem::Transport), None),
        (Err(Problem::Status), None), // An HTTP response is not a transport failure.
        (Err(Problem::Transport), None),
        (Err(Problem::Transport), None),
        (Err(Problem::Transport), Some(Problem::TransportCutoff)),
    ] {
        budget.finish_transfer(result);
        assert_eq!(budget.cutoff(), expected);
    }
    assert_eq!(budget.check_start(), Err(Problem::TransportCutoff));
}

#[test]
fn client_ignores_ambient_proxy_and_does_not_follow_redirects() {
    const CHILD: &str = "MOTOR_GO_HTTP_FIXTURE_PROXY";
    if let Ok(proxy) = std::env::var(CHILD) {
        let destination = TcpListener::bind("127.0.0.1:0").unwrap();
        destination.set_nonblocking(true).unwrap();
        let url = Url::parse(&format!(
            "http://{}/fixture",
            destination.local_addr().unwrap()
        ))
        .unwrap();
        let server = thread::spawn(move || {
            let guard = Instant::now() + Duration::from_secs(8);
            let mut socket = loop {
                match destination.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < guard, "fixture server was not contacted");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture listener: {error}"),
                }
            };
            socket.set_read_timeout(Some(MAX_WAIT)).unwrap();
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "GET /fixture HTTP/1.1\r\n");
            while line != "\r\n" {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            }
            write!(socket, "HTTP/1.1 302 Found\r\nLocation: {proxy}/unexpected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let client = Http::new().unwrap();
        let response = client.get(url, MAX_WAIT);
        server.join().unwrap();
        assert_eq!(response.unwrap().status(), StatusCode::FOUND);
        return;
    }

    let trap = TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let proxy = format!("http://{}", trap.local_addr().unwrap());
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(
                module_path!(),
                "::client_ignores_ambient_proxy_and_does_not_follow_redirects"
            )
            .split_once("::")
            .unwrap()
            .1,
        ])
        .env(CHILD, &proxy)
        .env("http_proxy", &proxy)
        .env("HTTP_PROXY", &proxy)
        .env("https_proxy", &proxy)
        .env("HTTPS_PROXY", &proxy)
        .env("ALL_PROXY", &proxy)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .unwrap();
    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child must run one test: {stdout}"
    );
}
