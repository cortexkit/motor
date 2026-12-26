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

    /// Reads the answer to its end and gives the connection time to go back.
    async fn finish(reply: reqwest::Response) {
        assert_eq!(reply.bytes().await.unwrap(), "{}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn jobs_after_one_another_share_a_connection_but_no_credentials() {
        let broker = Server::new().await;
        let config = Config {
            broker_url: Some(broker.url.clone()),
            ..Config::default()
        };
        for bearer in ["one", "two"] {
            // Each job has a client of its own.
            let client = Client::new(HostedJobState::new(&config));
            let reply = client
                .post_once("/v1/leases", &serde_json::json!({}), bearer)
                .await
                .unwrap();
            finish(reply).await;
        }
        let requests = broker.requests();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert_eq!(requests[0].len(), 2, "{requests:?}");
        for (request, bearer) in requests[0].iter().zip(["one", "two"]) {
            assert!(request.starts_with("POST /v1/leases "), "{request}");
            assert!(
                request.ends_with(&format!("Bearer {bearer}\n")),
                "{request}"
            );
        }
    }

    #[tokio::test]
    async fn a_changed_proxy_setting_takes_a_new_connection_through_it() {
        let (broker, proxy) = (Server::new().await, Server::new().await);
        let url = format!("{}/v1/leases", broker.url);
        for setting in [None, Some(&proxy.url), Some(&proxy.url), None] {
            let client = client_via(&broker.url, setting.cloned());
            finish(client.post(&url).body("{}").send().await.unwrap()).await;
        }
        // Through a proxy the request names the whole address.
        let whole = format!("POST {url} HTTP/1.1\n");
        assert_eq!(proxy.requests(), [[whole.clone(), whole]]);
        let direct = vec!["POST /v1/leases HTTP/1.1\n".to_owned()];
        assert_eq!(broker.requests(), [direct.clone(), direct]);
    }
}
