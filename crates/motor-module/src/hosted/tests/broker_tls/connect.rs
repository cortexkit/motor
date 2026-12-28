use super::{acceptor, Leaf};
use crate::hosted::shared_http;
use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{mpsc, Barrier},
    task::JoinSet,
};

pub(super) struct Proxy {
    pub(super) broker_url: String,
    url: String,
    tunnels: Arc<AtomicUsize>,
    _tasks: JoinSet<()>,
}

impl Proxy {
    pub(super) async fn new(host: &str, target: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let authority = format!("{host}:{}", target.port());
        let broker_url = format!("https://{authority}");
        let tunnels = Arc::new(AtomicUsize::new(0));
        let accepted = tunnels.clone();
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let mut forwarding = JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let authority = authority.clone();
                let accepted = accepted.clone();
                forwarding.spawn(async move {
                    let mut proxy = BufReader::new(stream);
                    let mut line = String::new();
                    proxy.read_line(&mut line).await.unwrap();
                    assert_eq!(line, format!("CONNECT {authority} HTTP/1.1\r\n"));
                    loop {
                        line.clear();
                        assert_ne!(proxy.read_line(&mut line).await.unwrap(), 0);
                        if line == "\r\n" {
                            break;
                        }
                        assert!(!line.to_ascii_lowercase().starts_with("authorization:"));
                    }
                    // Forward only to the fixture, never resolve the CONNECT hostname.
                    let mut upstream = TcpStream::connect(target).await.unwrap();
                    accepted.fetch_add(1, Ordering::SeqCst);
                    proxy
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = io::copy_bidirectional(&mut proxy, &mut upstream).await;
                });
            }
        });
        Self {
            broker_url,
            url,
            tunnels,
            _tasks: tasks,
        }
    }

    pub(super) fn client(&self) -> reqwest::Client {
        shared_http::client_via(&self.broker_url, Some(self.url.clone()))
    }

    pub(super) fn assert_one_tunnel(&self) {
        assert_eq!(self.tunnels.load(Ordering::SeqCst), 1);
    }
}

pub(super) async fn ten_held_posts_share_one_warmed_tunnel(leaf: &Leaf) {
    const JOBS: u8 = 10;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = Proxy::new("company-server.test", listener.local_addr().unwrap()).await;
    let acceptor = acceptor(leaf, &[b"h2", b"http/1.1"]);
    let (observed, mut requests) = mpsc::unbounded_channel();
    let release = Arc::new(Barrier::new(usize::from(JOBS) + 1));
    let held = release.clone();
    let mut origin = JoinSet::new();
    origin.spawn(async move {
        // Serve exactly one TLS connection. All jobs must fit on its HTTP/2 streams.
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await.unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
        let mut connection = h2::server::handshake(tls).await.unwrap();
        let mut streams = JoinSet::new();
        while let Some(Ok((request, mut respond))) = connection.accept().await {
            let observed = observed.clone();
            let held = held.clone();
            streams.spawn(async move {
                let (head, mut body) = request.into_parts();
                assert_eq!(head.method, http::Method::POST);
                assert_eq!(head.uri.path(), "/v1/leases");
                let mut bytes = Vec::new();
                while let Some(chunk) = body.data().await {
                    bytes.extend_from_slice(&chunk.unwrap());
                }
                let job: u8 = serde_json::from_slice(&bytes).unwrap();
                let credentials = head.headers.get_all(http::header::AUTHORIZATION);
                let credentials: Vec<_> = credentials
                    .iter()
                    .map(|value| value.to_str().unwrap().to_owned())
                    .collect();
                observed.send((job, credentials)).unwrap();
                if job != 0 {
                    held.wait().await;
                }
                respond
                    .send_response(http::Response::new(()), false)
                    .unwrap()
                    .send_data(b"{}".as_slice().into(), true)
                    .unwrap();
            });
        }
    });

    async fn post(proxy_client: reqwest::Client, url: String, job: u8) {
        let response = proxy_client
            .post(url)
            .bearer_auth(format!("job-{job}"))
            .json(&job)
            .send()
            .await
            .unwrap_or_else(|error| {
                panic!("job {job} did not receive an HTTP response: {error:?}")
            });
        assert_eq!(response.version(), http::Version::HTTP_2);
        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap(), "{}");
    }

    let url = format!("{}/v1/leases", proxy.broker_url);
    post(proxy.client(), url.clone(), 0).await;
    assert_eq!(
        requests.recv().await.unwrap(),
        (0, vec!["Bearer job-0".into()])
    );
    proxy.assert_one_tunnel();

    let mut jobs = JoinSet::new();
    for job in 1..=JOBS {
        jobs.spawn(post(proxy.client(), url.clone(), job));
    }
    let mut seen = Vec::new();
    for _ in 0..JOBS {
        let (job, credentials) = tokio::select! {
            request = requests.recv() => request.expect("the broker stopped reading HTTP/2 streams"),
            result = jobs.join_next() => panic!("a job finished before all ten were held: {result:?}"),
        };
        assert_eq!(credentials, [format!("Bearer job-{job}")]);
        seen.push(job);
    }
    seen.sort_unstable();
    assert!(seen.into_iter().eq(1..=JOBS));
    proxy.assert_one_tunnel();

    // Not one response can pass the barrier until all ten requests have arrived.
    release.wait().await;
    while let Some(result) = jobs.join_next().await {
        result.unwrap();
    }
    proxy.assert_one_tunnel();
}
