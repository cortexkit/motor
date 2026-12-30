//! The proxy of a company network, for the connections that ck-motor opens to the
//! internet. `cortexkit_tls::proxy` finds it, in the environment or in the settings
//! of macOS and Windows.

use cortexkit_tls::proxy::{self, ConnectOptions, ProxyError, ProxyErrorCode, ProxyStream};
use std::{net::IpAddr, sync::Arc};

/// Lets reqwest ask for the proxy at each new connection.
pub(super) fn for_reqwest() -> reqwest::Proxy {
    reqwest::Proxy::custom(|url| proxy_of(url).map(|proxy| proxy.url()))
}

/// Every address that a proxy was looked up for.
#[cfg(test)]
pub(super) static LOOKUPS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn proxy_of(url: &reqwest::Url) -> Option<proxy::Proxy> {
    #[cfg(test)]
    LOOKUPS.lock().unwrap().push(url.to_string());
    proxy::for_target(url.scheme(), url.host_str()?, url.port_or_known_default()?)
}

/// The proxy for requests to `url`, if there is one. Reading the computer's
/// settings can take seconds.
pub(super) fn for_url(url: &str) -> Option<proxy::Proxy> {
    proxy_of(&reqwest::Url::parse(url).ok()?)
}

/// The address of the proxy for a Git repository, if there is one for it.
pub(crate) fn for_repository(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    proxy_of(&url).map(|proxy| proxy.url())
}

/// What `proxy` did to a request to `url` that reqwest could not send, for
/// people. The caller passes the proxy that the request took: the settings can
/// have changed since, and reading them again would hold up other jobs.
pub(super) fn request_fault(
    proxy: Option<&proxy::Proxy>,
    url: &str,
    error: &reqwest::Error,
) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let fault = ProxyError::from_fault(proxy?, cortexkit_tls::fault(error))?;
    let port = url.port_or_known_default()?;
    Some(sentence(&fault, &format!("{}:{port}", url.host_str()?)))
}

/// What a proxy did to a connection to a build server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProxyFault {
    /// For people.
    pub sentence: String,
    /// The proxy answered that it doesn't connect to this server, or not with this
    /// name and password. Asking again gives the same answer. Without it the proxy
    /// gave no answer that counts, for example because the network just changed.
    pub refused: bool,
}

/// Opens the connection to a server at `HOST:PORT`. The error says what the proxy
/// did if it was the proxy's fault.
pub(super) async fn connect(endpoint: &str) -> Result<ProxyStream, Option<ProxyFault>> {
    let (host, port) = endpoint.rsplit_once(':').ok_or(None)?;
    ConnectOptions::new()
        .proxy_tls(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .connect("https", host, port.parse().map_err(|_| None)?)
        .await
        .map_err(|error| {
            let servers = format!("the build servers, such as {endpoint}");
            error.proxy().map(|_| ProxyFault {
                sentence: sentence(&error, &servers),
                refused: matches!(
                    error.code(),
                    ProxyErrorCode::Refused
                        | ProxyErrorCode::SignInRequired
                        | ProxyErrorCode::SignInUnsupported
                ),
            })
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

/// For people, when nothing at `endpoint` answered and no proxy is in between. A
/// server that restarts looks the same, so the sentence doesn't decide it.
pub(super) fn no_way_through(endpoint: &str, platform: &str) -> String {
    let port = endpoint.rsplit_once(':').map_or("8443", |(_, port)| port);
    let advice = if macos_local_network(endpoint, platform) {
        "Check that CortexKit is allowed under System Settings, Privacy & Security, Local Network. \
         If it is, this network blocks the connection:"
    } else {
        "If that stays so, this network blocks it:"
    };
    format!(
        "No connection gets through to the build server at {endpoint}. {advice} \
         ask its administrator to allow connections to the build servers, \
         such as {endpoint}, on port {port}."
    )
}

/// Whether the address itself points to a network macOS may gate on permission.
/// Do not resolve host names: a connection failure can include a DNS failure.
pub(super) fn macos_local_network(endpoint: &str, platform: &str) -> bool {
    if platform != "macos" {
        return false;
    }
    let host = endpoint.rsplit_once(':').map_or(endpoint, |(host, _)| host);
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    match endpoint.parse::<IpAddr>().or_else(|_| host.parse()) {
        Ok(IpAddr::V4(ip)) => ip.is_private() || ip.is_link_local(),
        Ok(IpAddr::V6(ip)) => ip.is_unique_local() || ip.is_unicast_link_local(),
        Err(_) => host
            .rsplit_once('.')
            .is_some_and(|(name, suffix)| !name.is_empty() && suffix.eq_ignore_ascii_case("local")),
    }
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
    const SIGN_IN: &str = "sign-in.example:7443";

    /// Runs `test` again in a process of its own, with a proxy in its environment:
    /// the variables count for a whole process. The proxy lets through `SERVER`,
    /// where something answers `hello`, wants a password for `SIGN_IN`, and refuses
    /// everything else.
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
                    if first == format!("CONNECT {SIGN_IN} HTTP/1.1\r\n") {
                        let sign_in = b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                            proxy-authenticate: Basic realm=\"proxy\"\r\ncontent-length: 0\r\n\r\n";
                        let _ = stream.write_all(sign_in).await;
                        return;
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

    #[test]
    fn macos_local_network_hint_matches_only_local_addresses() {
        for endpoint in [
            "10.0.0.1:8443",
            "172.16.0.1:8443",
            "172.31.255.254:8443",
            "192.168.1.1:8443",
            "169.254.1.1:8443",
            "[fc00::1]:8443",
            "[fdff::1]:8443",
            "[fe80::1]:8443",
            "[febf::1]:8443",
            "builder.local:8443",
            "builder.LOCAL:8443",
        ] {
            assert!(macos_local_network(endpoint, "macos"), "{endpoint}");
            for platform in ["linux", "windows"] {
                assert!(
                    !macos_local_network(endpoint, platform),
                    "{platform}: {endpoint}"
                );
            }
        }
        for endpoint in [
            "172.15.255.254:8443",
            "172.32.0.1:8443",
            "127.0.0.1:8443",
            "100.64.0.1:8443",
            "[::1]:8443",
            "[fe7f::1]:8443",
            "[fec0::1]:8443",
            "[::ffff:10.0.0.1]:8443",
            "builder:8443",
            "builder.local.example:8443",
        ] {
            assert!(!macos_local_network(endpoint, "macos"), "{endpoint}");
        }
    }

    #[test]
    fn connection_refusal_checks_macos_permission_before_suggesting_a_firewall_rule() {
        assert_eq!(
            no_way_through("[fd00::2]:7443", "macos"),
            "No connection gets through to the build server at [fd00::2]:7443. Check that \
             CortexKit is allowed under System Settings, Privacy & Security, Local Network. \
             If it is, this network blocks the connection: ask its administrator to allow \
             connections to the build servers, such as [fd00::2]:7443, on port 7443."
        );
        for (endpoint, platform) in [("builder.local:7443", "linux"), (SERVER, "macos")] {
            assert_eq!(
                no_way_through(endpoint, platform),
                format!(
                    "No connection gets through to the build server at {endpoint}. If that \
                         stays so, this network blocks it: ask its administrator to allow \
                         connections to the build servers, such as {endpoint}, on port 7443."
                )
            );
        }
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
        let refused = refused.sentence;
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
        let used = for_url(url).unwrap();
        let refused = request_fault(Some(&used), url, &error).unwrap();
        assert!(
            refused.ends_with("has to allow connections to broker.example:443."),
            "{refused}"
        );
        // The sentence is about the proxy that the request took, whatever the
        // settings of the computer say by now.
        std::env::set_var("HTTPS_PROXY", "http://later.example:3128");
        let same = request_fault(Some(&used), url, &error).unwrap();
        std::env::set_var("HTTPS_PROXY", &proxy);
        assert_eq!(same, refused);
        assert_eq!(request_fault(None, url, &error), None);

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
    async fn only_a_proxy_that_refuses_ends_the_attempts_at_a_server() {
        use super::super::tls::ConnectFailure;
        if !is_child() {
            let test =
                "hosted::proxy::tests::only_a_proxy_that_refuses_ends_the_attempts_at_a_server";
            return run_child(test, "").await;
        }
        for server in ["other.example:7443", SIGN_IN] {
            let fault = connect(server).await.unwrap_err();
            let failure = ConnectFailure::not_connected(fault);
            assert!(failure.proxy_fault.is_some(), "{failure:?}");
            assert!(!failure.server_unreachable(), "{failure:?}");
        }
        // The computer woke up in a network where nobody answers for the proxy yet.
        let unused = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = unused.local_addr().unwrap();
        drop(unused);
        std::env::set_var("HTTPS_PROXY", format!("http://{address}"));
        let failure = ConnectFailure::not_connected(connect(SERVER).await.unwrap_err());
        assert!(failure.server_unreachable(), "{failure:?}");
        let sentence = failure.proxy_fault.unwrap();
        assert!(sentence.ends_with("didn't answer."), "{sentence}");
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
