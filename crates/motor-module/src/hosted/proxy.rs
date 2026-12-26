//! The proxy of a company network, for the connections that ck-motor opens to the
//! internet. `cortexkit_tls::proxy` finds it, in the environment or in the settings
//! of macOS and Windows.

use cortexkit_tls::proxy::{self, ConnectOptions, ProxyError, ProxyErrorCode, ProxyStream};
use std::sync::Arc;

/// Lets reqwest ask for the proxy at each new connection.
pub(super) fn for_reqwest() -> reqwest::Proxy {
    reqwest::Proxy::custom(|url| proxy_of(url).map(|proxy| proxy.url()))
}

fn proxy_of(url: &reqwest::Url) -> Option<proxy::Proxy> {
    proxy::for_target(url.scheme(), url.host_str()?, url.port_or_known_default()?)
}

/// The address of the proxy for requests to `url`, if there is one. Reading the
/// computer's settings can take seconds.
pub(super) fn for_url(url: &str) -> Option<String> {
    proxy_of(&reqwest::Url::parse(url).ok()?).map(|proxy| proxy.url())
}

/// The address of the proxy for a Git repository, if there is one for it.
pub(crate) fn for_repository(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    proxy_of(&url).map(|proxy| proxy.url())
}

/// What the proxy did to a request that reqwest could not send, for people.
pub(super) fn request_fault(url: &str, error: &reqwest::Error) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let fault = ProxyError::from_fault(&proxy_of(&url)?, cortexkit_tls::fault(error))?;
    let port = url.port_or_known_default()?;
    Some(sentence(&fault, &format!("{}:{port}", url.host_str()?)))
}

/// Opens the connection to a server at `HOST:PORT`. The error is the sentence for
/// people if it was the proxy's fault.
pub(super) async fn connect(endpoint: &str) -> Result<ProxyStream, Option<String>> {
    let (host, port) = endpoint.rsplit_once(':').ok_or(None)?;
    ConnectOptions::new()
        .proxy_tls(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .connect("https", host, port.parse().map_err(|_| None)?)
        .await
        .map_err(|error| {
            let servers = format!("the build servers, such as {endpoint}");
            error.proxy().map(|_| sentence(&error, &servers))
        })
}

/// For people, when the server at `endpoint` showed a certificate that isn't the
/// build server's. That's what a proxy or a firewall does that opens encrypted
/// connections to look inside.
pub(super) async fn not_the_server(endpoint: &str) -> String {
    let target = endpoint.rsplit_once(':');
    let target = target.and_then(|(host, port)| Some((host.to_owned(), port.parse().ok()?)));
    // Reading the computer's settings can take seconds.
    let proxy = tokio::task::spawn_blocking(move || {
        let (host, port) = target?;
        proxy::for_target("https", &host, port)
    })
    .await
    .ok()
    .flatten();
    let who = match proxy {
        Some(proxy) => format!("The proxy {} probably inspects", proxy.address()),
        None => "A company's firewall may inspect".into(),
    };
    format!(
        "What answered there isn't the build server. {who} encrypted connections. Its \
         administrator has to let connections to the build servers, such as {endpoint}, \
         through without inspecting them."
    )
}

/// Whether ssh may go straight to a server on the internet. It isn't told of the
/// proxy: company proxies rarely let through anything but HTTPS.
pub(super) async fn ssh_is_direct() -> bool {
    // Reading the computer's settings can take seconds. The address belongs to
    // nobody and stands for any public one, so a NO_PROXY of `*` counts.
    tokio::task::spawn_blocking(|| proxy::for_target("ssh", "203.0.113.1", 22).is_none())
        .await
        .unwrap_or(true)
}

fn sentence(error: &ProxyError, target: &str) -> String {
    match error.code() {
        ProxyErrorCode::Refused => {
            format!("{error} Its administrator has to allow connections to {target}.")
        }
        _ => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{copy_bidirectional, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
    };

    const CHILD: &str = "MOTOR_TEST_PROXY_CHILD";
    /// The server behind the proxy. The name never resolves outside of it.
    const SERVER: &str = "server.example:7443";

    /// Runs `test` again in a process of its own, with a proxy in its environment:
    /// the variables count for a whole process. The proxy lets through `SERVER`,
    /// where something answers `hello`, and refuses everything else.
    async fn run_child(test: &str, no_proxy: &str) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_address = server.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = server.accept().await {
                let _ = stream.write_all(b"hello").await;
            }
        });
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut first = String::new();
                    stream.read_line(&mut first).await.unwrap();
                    let mut line = String::new();
                    while line != "\r\n" {
                        line.clear();
                        if stream.read_line(&mut line).await.unwrap() == 0 {
                            return;
                        }
                    }
                    if first != format!("CONNECT {SERVER} HTTP/1.1\r\n") {
                        let refusal = b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n";
                        let _ = stream.write_all(refusal).await;
                        return;
                    }
                    let mut server = TcpStream::connect(server_address).await.unwrap();
                    stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                    let _ = copy_bidirectional(&mut stream, &mut server).await;
                });
            }
        });
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child.args([test, "--exact", "--nocapture"]);
        for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"] {
            child.env_remove(name).env_remove(name.to_lowercase());
        }
        let output = child
            .env(CHILD, "1")
            .env("HTTPS_PROXY", format!("http://{address}"))
            .env("NO_PROXY", no_proxy)
            .output()
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{text}\n{errors}");
        assert!(text.contains("1 passed"), "{text}");
    }

    fn is_child() -> bool {
        std::env::var_os(CHILD).is_some()
    }

    #[tokio::test]
    async fn connections_go_through_the_proxy_and_its_refusal_is_a_sentence() {
        if !is_child() {
            let test = "hosted::proxy::tests::connections_go_through_the_proxy_and_its_refusal_is_a_sentence";
            return run_child(test, "").await;
        }
        let proxy = std::env::var("HTTPS_PROXY").unwrap();
        let mut hello = [0; 5];
        let mut stream = connect(SERVER).await.unwrap();
        stream.read_exact(&mut hello).await.unwrap();
        assert_eq!(&hello, b"hello");

        let refused = connect("other.example:7443").await.unwrap_err().unwrap();
        assert!(refused.contains(&proxy), "{refused}");
        assert!(
            refused.ends_with(
                "(403). Its administrator has to allow connections to the build servers, such as other.example:7443."
            ),
            "{refused}"
        );

        let inspected = not_the_server(SERVER).await;
        assert!(
            inspected.contains(&format!("The proxy {proxy} probably inspects")),
            "{inspected}"
        );
        assert!(inspected.contains(SERVER), "{inspected}");

        let url = "https://broker.example/v1/leases";
        let error = crate::hosted::http_client_builder()
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap_err();
        let refused = request_fault(url, &error).unwrap();
        assert!(
            refused.ends_with("has to allow connections to broker.example:443."),
            "{refused}"
        );

        assert!(!ssh_is_direct().await);
        let repository = |url| for_repository(url);
        assert_eq!(repository("https://git.example/a.git"), Some(proxy));
        assert_eq!(repository("ssh://git@git.example/a.git"), None);
        assert_eq!(repository("git@git.example:a.git"), None);

        // Local servers never go through the proxy, so connecting to this unused port fails directly.
        let unused = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = unused.local_addr().unwrap().to_string();
        drop(unused);
        assert_eq!(connect(&address).await.unwrap_err(), None);
    }

    #[tokio::test]
    async fn no_proxy_for_everything_leaves_ssh_alone() {
        if !is_child() {
            let test = "hosted::proxy::tests::no_proxy_for_everything_leaves_ssh_alone";
            return run_child(test, "*").await;
        }
        assert!(ssh_is_direct().await);
        let inspected = not_the_server(SERVER).await;
        assert!(
            inspected.contains("A company's firewall may inspect"),
            "{inspected}"
        );
        assert_eq!(for_repository("https://git.example/a.git"), None);
    }
}
