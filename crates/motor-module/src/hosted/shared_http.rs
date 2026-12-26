//! One HTTP client for each broker, so that a job can use the connection that
//! the job before it opened. Nothing in it belongs to an account: every request
//! brings its own credentials.
use std::{collections::BTreeMap, sync::Mutex, time::Duration};

/// Well below the time after which servers and home routers forget an idle
/// connection, so that a request rarely finds a dead one.
const IDLE: Duration = Duration::from_secs(30);

/// The client for this broker. Another proxy setting makes a new one, and the
/// connections through the old proxy end.
pub(super) async fn client(broker_url: &str) -> reqwest::Client {
    let url = broker_url.to_owned();
    // Reading the computer's settings can take seconds.
    let proxy = tokio::task::spawn_blocking(move || super::proxy::for_url(&url))
        .await
        .ok()
        .flatten();
    client_via(broker_url, proxy)
}

fn client_via(broker_url: &str, proxy: Option<String>) -> reqwest::Client {
    /// The proxy and the client of each broker.
    static CLIENTS: Mutex<BTreeMap<String, (Option<String>, reqwest::Client)>> =
        Mutex::new(BTreeMap::new());
    let mut clients = CLIENTS.lock().unwrap();
    if let Some((known, client)) = clients.get(broker_url) {
        if *known == proxy {
            return client.clone();
        }
    }
    let fixed = proxy.clone();
    let client = super::http_client_builder_via(reqwest::Proxy::custom(move |_| fixed.clone()))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(super::account::BROKER_TIMEOUT)
        .pool_idle_timeout(IDLE)
        .pool_max_idle_per_host(8)
        .build()
        .expect("HTTP client configuration");
    clients.insert(broker_url.to_owned(), (proxy, client.clone()));
    client
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hosted::{Client, HostedJobState},
        Config,
    };
    use std::sync::Arc;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    /// An HTTP server that keeps its connections open.
    struct Server {
        url: String,
        /// The first line and the credentials of the requests of each connection.
        connections: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl Server {
        async fn new() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let connections = Arc::new(Mutex::new(Vec::new()));
            let seen = connections.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let seen = seen.clone();
                    let number = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(Vec::new());
                        seen.len() - 1
                    };
                    tokio::spawn(async move {
                        let mut stream = BufReader::new(stream);
                        loop {
                            let (mut request, mut length) = (String::new(), 0);
                            loop {
                                let mut line = String::new();
                                if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                                    return;
                                }
                                let line = line.trim_end();
                                if line.is_empty() {
                                    break;
                                }
                                let lower = line.to_ascii_lowercase();
                                if let Some(value) = lower.strip_prefix("content-length:") {
                                    length = value.trim().parse().unwrap();
                                }
                                if request.is_empty() || lower.starts_with("authorization:") {
                                    request.push_str(line);
                                    request.push('\n');
                                }
                            }
                            let mut body = vec![0; length];
                            stream.read_exact(&mut body).await.unwrap();
                            seen.lock().unwrap()[number].push(request);
                            let reply = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}";
                            stream.write_all(reply.as_bytes()).await.unwrap();
                        }
                    });
                }
            });
            Self { url, connections }
        }

        fn requests(&self) -> Vec<Vec<String>> {
            self.connections.lock().unwrap().clone()
        }
    }

    /// Sends requests until one arrives on a connection that was open before. A
    /// connection returns to the client only a moment after its answer was read.
    async fn until_reused<F: std::future::Future<Output = ()>>(
        server: &Server,
        mut send: impl FnMut(usize) -> F,
    ) {
        let started = tokio::time::Instant::now();
        for number in 1.. {
            let open = server.requests().len();
            send(number).await;
            if server.requests().len() == open {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "every request opened a connection: {:?}",
                server.requests()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn jobs_after_one_another_share_a_connection_but_no_credentials() {
        let broker = Server::new().await;
        let config = Config {
            broker_url: Some(broker.url.clone()),
            ..Config::default()
        };
        let config = &config;
        let job = |number: usize| async move {
            // Each job has a client of its own.
            let reply = Client::new(HostedJobState::new(config))
                .post_once(
                    "/v1/leases",
                    &serde_json::json!({}),
                    &format!("job-{number}"),
                )
                .await
                .unwrap();
            assert_eq!(reply.bytes().await.unwrap(), "{}");
        };
        job(0).await;
        until_reused(&broker, job).await;
        let requests = broker.requests();
        let shared = requests.iter().find(|requests| requests.len() > 1).unwrap();
        for request in shared {
            assert!(request.starts_with("POST /v1/leases "), "{request}");
            assert_eq!(request.matches("Bearer job-").count(), 1, "{request}");
        }
        assert_ne!(shared[0], shared[1]);
    }

    #[tokio::test]
    async fn a_changed_proxy_setting_takes_a_new_connection_through_it() {
        let (broker, proxy) = (Server::new().await, Server::new().await);
        let address = &format!("{}/v1/leases", broker.url);
        let (broker_url, proxy_url) = (&broker.url, &proxy.url);
        let send = |proxy: Option<String>| async move {
            let request = client_via(broker_url, proxy).post(address).body("{}");
            let reply = request.send().await.unwrap();
            assert_eq!(reply.bytes().await.unwrap(), "{}");
        };
        send(None).await;
        assert_eq!(broker.requests().len(), 1);
        send(Some(proxy_url.clone())).await;
        until_reused(&proxy, |_| send(Some(proxy_url.clone()))).await;
        assert_eq!(broker.requests().len(), 1);
        send(None).await;
        assert_eq!(broker.requests().len(), 2);
        // Through a proxy the request names the whole address.
        for request in proxy.requests().iter().flatten() {
            assert_eq!(*request, format!("POST {address} HTTP/1.1\n"));
        }
        for request in broker.requests().iter().flatten() {
            assert_eq!(request, "POST /v1/leases HTTP/1.1\n");
        }
    }
}
