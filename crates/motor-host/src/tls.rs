use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer},
    ServerConfig,
};

/// Builds the hosted relay's TLS server config from its certificate chain and key.
pub fn server_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<ServerConfig, rustls::Error> {
    install_provider();
    ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
}

pub(crate) fn http_client_builder() -> reqwest::blocking::ClientBuilder {
    install_provider();
    reqwest::blocking::Client::builder().use_rustls_tls()
}

fn install_provider() {
    // Reqwest has no built-in TLS provider with these Cargo features and
    // panics without a process default. Library callers and tests can build
    // clients without running main.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}
