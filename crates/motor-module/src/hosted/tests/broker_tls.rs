use super::super::{broker_tls_config, http_client_builder, tls};
use rustls::{
    pki_types::{PrivatePkcs8KeyDer, ServerName},
    CertificateError, Error as TlsError, NamedGroup,
};
use sha2::{Digest, Sha256};
use std::{
    error::Error as StdError,
    ffi::OsString,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

mod connect;

#[test]
fn broker_tls_config_is_shared_and_keeps_provider_order_and_alpn() {
    // Both handles point at one shared config built once per process.
    let first = broker_tls_config();
    let second = broker_tls_config();
    assert!(std::ptr::eq(first, second));
    assert_eq!(
        first.alpn_protocols,
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    );

    let groups: Vec<_> = first
        .crypto_provider()
        .kx_groups
        .iter()
        .map(|group| group.name())
        .collect();
    assert_eq!(groups.first(), Some(&NamedGroup::X25519MLKEM768));
    assert!(groups.contains(&NamedGroup::X25519));

    // Reqwest accepts the preconfigured rustls config.
    http_client_builder().build().unwrap();
}

struct Authority {
    cert: rcgen::Certificate,
    key: rcgen::KeyPair,
}

fn authority(common_name: &str) -> Authority {
    let mut params = rcgen::CertificateParams::default();
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, common_name);
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::DigitalSignature,
    ];
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    Authority { cert, key }
}

struct Leaf {
    cert: rcgen::Certificate,
    key: rcgen::KeyPair,
}

fn leaf(
    issuer: &Authority,
    name: &str,
    change: impl FnOnce(&mut rcgen::CertificateParams),
) -> Leaf {
    let mut params = rcgen::CertificateParams::new(vec![name.to_owned()]).unwrap();
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    change(&mut params);
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &issuer.cert, &issuer.key).unwrap();
    Leaf { cert, key }
}

struct HttpsServer {
    addr: SocketAddr,
    requests: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for HttpsServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn acceptor(leaf: &Leaf, alpn: &[&[u8]]) -> tokio_rustls::TlsAcceptor {
    let mut config = motor_host::tls::server_config(
        vec![leaf.cert.der().clone()],
        PrivatePkcs8KeyDer::from(leaf.key.serialize_der()).into(),
    )
    .unwrap();
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

async fn serve(leaf: &Leaf) -> HttpsServer {
    let acceptor = acceptor(leaf, &[b"http/1.1"]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let count = count.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                let mut buf = [0u8; 1024];
                let read = tokio::time::timeout(Duration::from_secs(10), tls.read(&mut buf)).await;
                if !matches!(read, Ok(Ok(n)) if n > 0) {
                    return;
                }
                count.fetch_add(1, Ordering::SeqCst);
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = tls.flush().await;
            });
        }
    });
    HttpsServer {
        addr,
        requests,
        task,
    }
}

fn client_for(addr: SocketAddr, host: &str) -> reqwest::Client {
    http_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .resolve(host, addr)
        .build()
        .unwrap()
}

fn is_cert_error(
    err: &(dyn StdError + 'static),
    want: fn(&CertificateError) -> bool,
    debug_name: &str,
) -> bool {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(source) = current {
        if let Some(TlsError::InvalidCertificate(cert)) = source.downcast_ref::<TlsError>() {
            return want(cert);
        }
        current = source.source();
    }
    format!("{err:?}").contains(debug_name)
}

struct CertEnvGuard {
    file: Option<OsString>,
    dir: Option<OsString>,
}

impl CertEnvGuard {
    // cortexkit-tls has no in-memory test hook; its SSL_CERT_FILE override (the one
    // its own public test uses) stands in for the computer's certificate list.
    fn set(pem_path: &Path) -> Self {
        let guard = Self {
            file: std::env::var_os("SSL_CERT_FILE"),
            dir: std::env::var_os("SSL_CERT_DIR"),
        };
        std::env::set_var("SSL_CERT_FILE", pem_path);
        std::env::remove_var("SSL_CERT_DIR");
        guard
    }
}

impl Drop for CertEnvGuard {
    fn drop(&mut self) {
        match &self.file {
            Some(value) => std::env::set_var("SSL_CERT_FILE", value),
            None => std::env::remove_var("SSL_CERT_FILE"),
        }
        match &self.dir {
            Some(value) => std::env::set_var("SSL_CERT_DIR", value),
            None => std::env::remove_var("SSL_CERT_DIR"),
        }
    }
}

// One test owns the process-wide computer list: it reads SSL_CERT_FILE once and
// caches it, so every assertion that depends on that list lives here.
#[tokio::test]
async fn computer_list_fallback_for_broker_https_and_pinned_host_rules() {
    let company = authority("Motor Test Company Root");
    let stranger = authority("Motor Test Stranger Root");
    let scratch = cortexkit_test_support::ScratchDir::new("ck-motor-broker-tls");
    let pem_path: PathBuf = scratch.join("company-root.pem");
    std::fs::write(&pem_path, company.cert.pem()).unwrap();
    let _env = CertEnvGuard::set(&pem_path);

    assert!(!cortexkit_tls::used_computer_list());
    let company_leaf = leaf(&company, "company-server.test", |_| {});
    let right_pin = motor_lease::base64url(&Sha256::digest(company_leaf.key.public_key_der()));
    let server1 = serve(&company_leaf).await;

    let direct = client_for(server1.addr, "company-server.test")
        .get(format!(
            "https://company-server.test:{}/v1/tenant",
            server1.addr.port()
        ))
        .send()
        .await
        .expect("the broker trusts the computer's root without a proxy");
    assert_eq!(direct.status(), reqwest::StatusCode::OK);
    assert_eq!(direct.version(), reqwest::Version::HTTP_11);
    assert_eq!(direct.text().await.unwrap(), "ok");
    assert!(cortexkit_tls::used_computer_list());
    assert_eq!(server1.requests.load(Ordering::SeqCst), 1);

    let proxy = connect::Proxy::new("company-server.test", server1.addr).await;
    let reply = proxy
        .client()
        .get(format!("{}/v1/tenant", proxy.broker_url))
        .send()
        .await
        .expect("broker client trusts a server signed by the computer's root");
    assert_eq!(reply.status(), reqwest::StatusCode::OK);
    assert_eq!(reply.version(), reqwest::Version::HTTP_11);
    assert_eq!(reply.text().await.unwrap(), "ok");
    proxy.assert_one_tunnel();
    assert!(cortexkit_tls::used_computer_list());
    assert_eq!(server1.requests.load(Ordering::SeqCst), 2);

    // Same trusted issuer, wrong server name: refused before any HTTP request.
    let wrong_name_err = client_for(server1.addr, "other-name.test")
        .get(format!(
            "https://other-name.test:{}/v1/tenant",
            server1.addr.port()
        ))
        .send()
        .await
        .expect_err("wrong server name is refused even from the computer's root");
    assert!(
        is_cert_error(
            &wrong_name_err,
            |error| matches!(
                error,
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. }
            ),
            "NotValidForName",
        ),
        "{wrong_name_err:?}"
    );
    assert_eq!(server1.requests.load(Ordering::SeqCst), 2);

    // Expired certificate from the computer's root: still refused.
    let expired_leaf = leaf(&company, "expired.test", |params| {
        params.not_before = rcgen::date_time_ymd(2020, 1, 1);
        params.not_after = rcgen::date_time_ymd(2020, 1, 2);
    });
    let expired_server = serve(&expired_leaf).await;
    let expired_err = client_for(expired_server.addr, "expired.test")
        .get(format!(
            "https://expired.test:{}/v1/tenant",
            expired_server.addr.port()
        ))
        .send()
        .await
        .expect_err("expired certificate is refused even from the computer's root");
    assert!(
        is_cert_error(
            &expired_err,
            |error| matches!(
                error,
                CertificateError::Expired | CertificateError::ExpiredContext { .. }
            ),
            "Expired",
        ),
        "{expired_err:?}"
    );
    assert_eq!(expired_server.requests.load(Ordering::SeqCst), 0);

    // An issuer on neither list stays refused.
    let stranger_leaf = leaf(&stranger, "stranger.test", |_| {});
    let stranger_server = serve(&stranger_leaf).await;
    let stranger_err = client_for(stranger_server.addr, "stranger.test")
        .get(format!(
            "https://stranger.test:{}/v1/tenant",
            stranger_server.addr.port()
        ))
        .send()
        .await
        .expect_err("a root on neither list is refused");
    assert!(
        is_cert_error(
            &stranger_err,
            |error| matches!(error, CertificateError::UnknownIssuer),
            "UnknownIssuer",
        ),
        "{stranger_err:?}"
    );
    assert_eq!(stranger_server.requests.load(Ordering::SeqCst), 0);

    // Pinned TLS to motor-host checks only the public-key pin: a certificate that the
    // computer's list just accepted does not rescue a wrong pin.
    let wrong_pin = motor_lease::base64url(&[0u8; 32]);
    assert_ne!(wrong_pin, right_pin);
    let tcp = TcpStream::connect(server1.addr).await.unwrap();
    let bad_pin =
        tokio_rustls::TlsConnector::from(Arc::new(tls::client_config(wrong_pin).unwrap()))
            .connect(ServerName::try_from("company-server.test").unwrap(), tcp)
            .await
            .expect_err("computer-list certificate must not satisfy a wrong pin");
    assert!(
        bad_pin.to_string().contains("hosted_spki_mismatch"),
        "{bad_pin:?}"
    );

    let tcp = TcpStream::connect(server1.addr).await.unwrap();
    tokio_rustls::TlsConnector::from(Arc::new(tls::client_config(right_pin).unwrap()))
        .connect(ServerName::try_from("company-server.test").unwrap(), tcp)
        .await
        .expect("the right pin accepts the host certificate");

    // Broker TLS still offers and negotiates the post-quantum hybrid group first.
    let tcp = TcpStream::connect(server1.addr).await.unwrap();
    let tls_stream = tokio_rustls::TlsConnector::from(Arc::new(broker_tls_config().clone()))
        .connect(ServerName::try_from("company-server.test").unwrap(), tcp)
        .await
        .expect("broker TLS config completes a handshake");
    assert_eq!(
        tls_stream
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .map(|group| group.name()),
        Some(NamedGroup::X25519MLKEM768)
    );

    // The test CA must also verify when HTTP/2 is negotiated inside a CONNECT tunnel.
    tokio::time::timeout(
        Duration::from_secs(15),
        connect::ten_held_posts_share_one_warmed_tunnel(&company_leaf),
    )
    .await
    .expect("ten held HTTP/2 requests did not complete");
}
