use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    process::Command,
    thread,
    time::Instant,
};

use super::*;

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
