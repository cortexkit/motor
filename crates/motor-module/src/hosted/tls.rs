use super::{now_s, Error};
use crate::transport::{Channel, Duplex};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::SigningKey;
use motor_lease::{Claims, LeaseResponse, Prelude, Purpose, Version1};
use motor_protocol::Uuid;
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};
use sha2::{Digest, Sha256};
use std::{io, sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use x509_cert::der::{Decode, Encode};

#[derive(Debug)]
struct PinVerifier {
    pin: String,
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}
impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let cert = x509_cert::Certificate::from_der(end.as_ref())
            .map_err(|_| rustls::Error::General("invalid host certificate".into()))?;
        let spki = cert
            .tbs_certificate
            .subject_public_key_info
            .to_der()
            .map_err(|_| rustls::Error::General("invalid host SPKI".into()))?;
        if motor_lease::base64url(&Sha256::digest(spki)) != self.pin {
            return Err(rustls::Error::General("hosted_spki_mismatch".into()));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

// The authenticated broker supplies the compact token. Parsing its claims here
// binds the challenge to that response; only the host verifies its JWS signature.
pub(super) fn claims(
    id: Uuid,
    lease: &LeaseResponse,
    key: &SigningKey,
    purpose: Purpose,
) -> Result<Claims, Error> {
    // The broker signs what it sends here, so a token of another form, or one that
    // breaks the rules this ck-motor knows, comes from newer rules.
    let encoded = lease.job_token.split('.').nth(1);
    let claims: Claims = encoded
        .and_then(|encoded| URL_SAFE_NO_PAD.decode(encoded).ok())
        .and_then(|claims| serde_json::from_slice(&claims).ok())
        .ok_or(Error::ClientTooOld)?;
    let jwk = motor_lease::RequesterJwk::from_key(&key.verifying_key());
    let now = now_s();
    // Name the first failed binding so a refused lease is diagnosable from the
    // log. Every value logged here is public lease metadata, never the token.
    let failed = [
        ("job_id", lease.job_id != id.to_string()),
        ("jti", claims.jti != lease.job_id),
        ("placement", claims.placement != lease.placement),
        ("purpose", claims.purpose != purpose),
        ("max_s", claims.max_s != lease.max_s),
        ("iss", claims.iss != motor_lease::ISSUER),
        ("aud", claims.aud != lease.placement.host),
        ("iat", claims.iat > now.saturating_add(60)),
        ("exp", claims.exp <= now),
        (
            "token_expires_at_ms",
            lease.token_expires_at_ms != claims.exp.saturating_mul(1000)
                || lease.token_expires_at_ms <= now.saturating_mul(1000),
        ),
        ("cnf", motor_lease::bind_requester(&claims, &jwk).is_err()),
        ("cache_write", !claims.cache_write_accepted()),
        ("mem_burst_mib", !claims.mem_burst_mib_accepted()),
        (
            "workspace_key_hash",
            claims.workspace_key_hash.as_deref().is_some_and(|hash| {
                hash.len() != 43
                    || !hash
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            }),
        ),
    ]
    .into_iter()
    .find_map(|(field, failed)| failed.then_some(field));
    if let Some(field) = failed {
        tracing::info!(job_id = %id, field, "hosted lease claims mismatch");
        // Signing in again wouldn't help against a wrong clock, so it's named.
        return Err(match field {
            "iat" => Error::ClockBehind((claims.iat - now + 30) / 60),
            // This permission has ended, or belongs to another key.
            "exp" | "cnf" => Error::Auth,
            _ => Error::ClientTooOld,
        });
    }
    Ok(claims)
}

#[cfg(test)]
mod workspace_claim_tests {
    use super::*;

    #[test]
    fn a_clock_that_is_behind_is_named() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../motor-lease/contracts/cloud/job-tokens-workspace.json"
        ))
        .unwrap();
        let requester = SigningKey::from_bytes(&std::array::from_fn(|i| 32 + i as u8));
        let mut c: Claims =
            serde_json::from_str(fixture["tokens"]["run"]["claims"].as_str().unwrap()).unwrap();
        let id = Uuid::parse_str(&c.jti).unwrap();
        let mut check = |behind_s: u64| {
            c.iat = now_s() + behind_s;
            c.exp = c.iat + 300;
            let lease = LeaseResponse {
                lease_id: id.to_string(),
                job_id: id.to_string(),
                placement: c.placement.clone(),
                endpoint: "unused".into(),
                endpoint_spki_sha256: String::new(),
                job_token: motor_lease::sign_token(&c, "test", &requester).unwrap(),
                token_expires_at_ms: c.exp * 1000,
                max_s: c.max_s,
                reserved_vcpu_ms: 0,
            };
            claims(id, &lease, &requester, Purpose::Run)
        };
        assert!(check(30).is_ok());
        let error = check(600).err().unwrap();
        assert_eq!(error, Error::ClockBehind(10));
        assert_eq!(
            error.detail(),
            "hosted_clock_behind: this computer's clock is about 10 minutes behind; \
             set it to the right time, then start the job again"
        );
    }

    #[test]
    fn hosted_claims_accept_optional_workspace_hash_and_refuse_malformed_hash() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../motor-lease/contracts/cloud/job-tokens-workspace.json"
        ))
        .unwrap();
        let requester = SigningKey::from_bytes(&std::array::from_fn(|i| 32 + i as u8));
        for (name, purpose) in [("run", Purpose::Run), ("attach", Purpose::Attach)] {
            let mut c: Claims =
                serde_json::from_str(fixture["tokens"][name]["claims"].as_str().unwrap()).unwrap();
            c.iat = now_s();
            c.exp = c.iat + 300;
            let id = Uuid::parse_str(&c.jti).unwrap();
            for (hash, accepted) in [
                (c.workspace_key_hash.clone(), true),
                (None, true),
                (Some("A".repeat(42)), false),
                (Some(format!("{}=", "A".repeat(42))), false),
            ] {
                c.workspace_key_hash = hash;
                let lease = LeaseResponse {
                    lease_id: id.to_string(),
                    job_id: id.to_string(),
                    placement: c.placement.clone(),
                    endpoint: "unused".into(),
                    endpoint_spki_sha256: String::new(),
                    job_token: motor_lease::sign_token(&c, "test", &requester).unwrap(),
                    token_expires_at_ms: c.exp * 1000,
                    max_s: c.max_s,
                    reserved_vcpu_ms: 0,
                };
                assert_eq!(claims(id, &lease, &requester, purpose).is_ok(), accepted);
            }
        }
    }
}

/// A failed connection to a hosted runner: the error ck-motor reports, the step
/// that failed, and the reason the host gave when it refused the lease. Only
/// public step names and the host's short reason code are kept, so the whole
/// value is safe to log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ConnectFailure {
    pub error: Error,
    /// One of `claims`, `proxy_refused`, `proxy_unreachable`, `tls`, `ssh`,
    /// `lease_hello`, `challenge`, `lease_ok`, `runner_hello` or `timeout`.
    pub step: &'static str,
    pub host_reason: Option<String>,
    /// What the proxy did, or a firewall that inspects connections, for people.
    /// A sentence for people about what is in between: a proxy, or a network that
    /// lets nothing through.
    pub proxy_fault: Option<String>,
}
impl ConnectFailure {
    /// Whether there was no encrypted connection to the server at all, and no
    /// proxy that refused one. Nothing of the lease has left this computer then.
    pub(super) fn server_unreachable(&self) -> bool {
        matches!(self.step, "tls" | "proxy_unreachable") && self.error == Error::Connect
    }
    /// There was no connection to the server. `fault` is what the proxy did, if it
    /// was the proxy's fault.
    pub(super) fn not_connected(fault: Option<super::proxy::ProxyFault>) -> Box<Self> {
        let step = match &fault {
            None => "tls",
            Some(fault) if fault.refused => "proxy_refused",
            Some(_) => "proxy_unreachable",
        };
        Box::new(Self {
            proxy_fault: fault.map(|fault| fault.sentence),
            ..*Self::at(step, Error::Connect)
        })
    }
    pub(super) fn at(step: &'static str, error: Error) -> Box<Self> {
        Box::new(Self {
            error,
            step,
            host_reason: None,
            proxy_fault: None,
        })
    }
    /// The host refused at `step` with `reason`. A reason that is not a short
    /// code is replaced, so a misbehaving host cannot write arbitrary text
    /// into our log.
    fn refused(step: &'static str, reason: &str) -> Box<Self> {
        let logged = if reason.len() <= 32
            && reason
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            reason
        } else {
            "unrecognized"
        };
        Box::new(Self {
            error: Error::from_host(reason),
            step,
            host_reason: Some(logged.into()),
            proxy_fault: None,
        })
    }
}

pub(super) fn client_config(pin: String) -> Result<rustls::ClientConfig, Error> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let verifier = PinVerifier {
        pin,
        algorithms: provider.signature_verification_algorithms,
    };
    Ok(
        rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|_| Error::Connect)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth(),
    )
}

pub(super) async fn connect(
    id: Uuid,
    lease: &LeaseResponse,
    key: &SigningKey,
    purpose: Purpose,
) -> Result<Channel, Box<ConnectFailure>> {
    let claims = claims(id, lease, key, purpose).map_err(|e| ConnectFailure::at("claims", e))?;
    tokio::time::timeout(Duration::from_secs(60), async {
        let tls_failed = |error| ConnectFailure::at("tls", error);
        let config = client_config(lease.endpoint_spki_sha256.clone()).map_err(tls_failed)?;
        let stream = super::proxy::connect(&lease.endpoint)
            .await
            .map_err(|fault| {
                let mut failure = ConnectFailure::not_connected(fault);
                failure
                    .proxy_fault
                    .get_or_insert_with(|| super::proxy::no_way_through(&lease.endpoint));
                failure
            })?;
        // SNI is only a TLS routing hint. The verifier above uses neither names
        // nor trust roots: the lease's SPKI is the sole certificate identity.
        let name =
            ServerName::try_from("hosted.invalid").map_err(|_| tls_failed(Error::Connect))?;
        let connected = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(name, stream)
            .await;
        let tls = match connected {
            Ok(tls) => tls,
            Err(e) if e.to_string().contains("hosted_spki_mismatch") => {
                return Err(Box::new(ConnectFailure {
                    proxy_fault: Some(super::proxy::not_the_server(&lease.endpoint).await),
                    ..*tls_failed(Error::Spki)
                }))
            }
            Err(_) => {
                return Err(Box::new(ConnectFailure {
                    proxy_fault: Some(super::proxy::no_way_through(&lease.endpoint)),
                    ..*tls_failed(Error::Connect)
                }))
            }
        };
        authenticate(Box::new(tls), lease, key, &claims).await
    })
    .await
    .unwrap_or_else(|_| Err(ConnectFailure::at("timeout", Error::Connect)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{pki_types::PrivatePkcs8KeyDer, NamedGroup};

    #[tokio::test]
    async fn hosted_client_and_server_prefer_and_negotiate_hybrid_tls() {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["not-the-host.invalid".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let pin = motor_lease::base64url(&Sha256::digest(key.public_key_der()));
        let client = client_config(pin).unwrap();
        let server = motor_host::tls::server_config(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();

        for (role, provider) in [
            ("ck-motor", client.crypto_provider()),
            ("motor-host", server.crypto_provider()),
        ] {
            let groups: Vec<_> = provider
                .kx_groups
                .iter()
                .map(|group| group.name())
                .collect();
            assert_eq!(groups.first(), Some(&NamedGroup::X25519MLKEM768), "{role}");
            assert!(groups.contains(&NamedGroup::X25519), "{role}");
        }

        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let sni = ServerName::try_from("hosted.invalid").unwrap();
        let (client, server) = tokio::try_join!(
            connector.connect(sni, client_io),
            acceptor.accept(server_io)
        )
        .unwrap();
        let hybrid = Some(NamedGroup::X25519MLKEM768);
        assert_eq!(
            client
                .get_ref()
                .1
                .negotiated_key_exchange_group()
                .map(|g| g.name()),
            hybrid
        );
        assert_eq!(
            server
                .get_ref()
                .1
                .negotiated_key_exchange_group()
                .map(|g| g.name()),
            hybrid
        );
    }
}

// Both transports authenticate the server before handing us a pipe. No token
// is written until either the TLS SPKI or the SSH host key has been pinned.
pub(super) async fn authenticate(
    mut pipe: Box<dyn Duplex>,
    lease: &LeaseResponse,
    key: &SigningKey,
    claims: &Claims,
) -> Result<Channel, Box<ConnectFailure>> {
    // A host that refuses the token answers the hello itself; a connection
    // that closes here instead (for example an SSH forward with nothing
    // listening behind it) is a connect failure at the same step.
    let at = ConnectFailure::at;
    write(
        &mut pipe,
        &Prelude::LeaseHello {
            v: Version1,
            token: lease.job_token.clone(),
            requester_jwk: motor_lease::RequesterJwk::from_key(&key.verifying_key()),
        },
    )
    .await
    .map_err(|_| at("lease_hello", Error::Connect))?;
    let challenge = match read(&mut pipe)
        .await
        .map_err(|_| at("lease_hello", Error::Connect))?
    {
        Prelude::Challenge(c) => c,
        Prelude::LeaseRefused { reason } => {
            return Err(ConnectFailure::refused("lease_hello", &reason))
        }
        _ => return Err(at("lease_hello", Error::Auth)),
    };
    let sig = motor_lease::sign_challenge(&challenge, claims, key, now_s())
        .map_err(|_| at("challenge", Error::Auth))?;
    write(&mut pipe, &Prelude::ChallengeResponse { sig })
        .await
        .map_err(|_| at("challenge", Error::Connect))?;
    match read(&mut pipe)
        .await
        .map_err(|_| at("lease_ok", Error::Connect))?
    {
        // A host that refuses tenant runner initialization says so before the
        // runner's hello; keep its reason instead of reporting a lost connection.
        Prelude::LeaseOk {} => Channel::from_hosted(pipe).await.map_err(|error| {
            let mut failure = error
                .get_ref()
                .and_then(|source| source.downcast_ref::<crate::transport::HostedHelloRefusal>())
                .map(|refusal| ConnectFailure::refused("runner_hello", &refusal.0))
                .unwrap_or_else(|| at("runner_hello", Error::Connect));
            if error.to_string() == "hosted runner protocol version mismatch" {
                failure.host_reason = Some("runner_version_mismatch".into());
            }
            failure
        }),
        Prelude::LeaseRefused { reason } => Err(ConnectFailure::refused("lease_ok", &reason)),
        _ => Err(at("lease_ok", Error::Auth)),
    }
}
pub(super) async fn write<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &Prelude,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(frame).map_err(io::Error::other)?;
    writer
        .write_u32(bytes.len().try_into().map_err(io::Error::other)?)
        .await?;
    writer.write_all(&bytes).await?;
    writer.flush().await
}
pub(super) async fn read<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Prelude> {
    let len = reader.read_u32().await? as usize;
    if len > 1024 * 1024 {
        return Err(io::Error::other("oversized lease prelude"));
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

#[cfg(test)]
mod mem_burst_claim_tests {
    use super::*;

    #[test]
    fn hosted_claims_accept_burst_vectors_and_validate_optional_allowance() {
        let vector: serde_json::Value = serde_json::from_str(include_str!(
            "../../../motor-lease/contracts/cloud/mem-burst.json"
        ))
        .unwrap();
        let requester = SigningKey::from_bytes(&std::array::from_fn(|i| 32 + i as u8));
        assert_eq!(
            serde_json::to_value(motor_lease::RequesterJwk::from_key(
                &requester.verifying_key()
            ))
            .unwrap(),
            vector["registered"][0]["request"]["body"]["requester_jwk"]
        );
        for case in vector["registered"].as_array().unwrap() {
            for pointer in [
                "/run/body",
                "/rerequest/body",
                "/resigned/body",
                "/reattach/reply/body",
                "/replace/reply/body",
            ] {
                let mut lease: LeaseResponse =
                    serde_json::from_value(case.pointer(pointer).unwrap().clone()).unwrap();
                let payload = lease.job_token.split('.').nth(1).unwrap();
                let mut c: Claims =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
                // Refresh only the fixture clock; the client checks expiration
                // against the live clock rather than the vector's broker clock.
                c.iat = now_s();
                c.exp = c.iat + 300;
                lease.token_expires_at_ms = c.exp * 1000;
                let id = Uuid::parse_str(&c.jti).unwrap();
                let allowance = c.mem_burst_mib.unwrap();
                for (burst, accepted) in [
                    (None, true),
                    (Some(allowance), true),
                    (Some(0), false),
                    (Some(allowance - 1), false),
                    (Some(allowance + 1), false),
                ] {
                    c.mem_burst_mib = burst;
                    lease.job_token = motor_lease::sign_token(&c, "test", &requester).unwrap();
                    assert_eq!(claims(id, &lease, &requester, c.purpose).is_ok(), accepted);
                }
                let mut value = serde_json::to_value(&c).unwrap();
                for invalid in [
                    serde_json::json!(null),
                    serde_json::json!(1.5),
                    serde_json::json!("2048"),
                ] {
                    value["mem_burst_mib"] = invalid;
                    lease.job_token = format!(
                        "unused.{}.unused",
                        motor_lease::base64url(&serde_json::to_vec(&value).unwrap())
                    );
                    assert!(matches!(
                        claims(id, &lease, &requester, c.purpose),
                        Err(Error::ClientTooOld)
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod cache_write_claim_tests {
    use super::*;

    fn fixture() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../../../motor-lease/contracts/cloud/job-tokens-cache-write.json"
        ))
        .unwrap()
    }

    fn requester() -> SigningKey {
        SigningKey::from_bytes(&std::array::from_fn(|i| 32 + i as u8))
    }

    fn lease(c: &mut Claims) -> LeaseResponse {
        c.iat = now_s();
        c.exp = c.iat + 300;
        LeaseResponse {
            lease_id: c.jti.clone(),
            job_id: c.jti.clone(),
            placement: c.placement.clone(),
            endpoint: "unused".into(),
            endpoint_spki_sha256: String::new(),
            job_token: motor_lease::sign_token(c, "test", &requester()).unwrap(),
            token_expires_at_ms: c.exp * 1000,
            max_s: c.max_s,
            reserved_vcpu_ms: 0,
        }
    }

    #[test]
    fn hosted_reader_accepts_published_registered_cache_write_claims() {
        let v = fixture();
        for case in v["registered"].as_array().unwrap() {
            for (name, purpose) in [
                ("run_bytes", Purpose::Run),
                ("attach_bytes", Purpose::Attach),
            ] {
                let mut c: Claims =
                    serde_json::from_str(case[name]["claims"].as_str().unwrap()).unwrap();
                let lease = lease(&mut c);
                assert_eq!(
                    claims(
                        Uuid::parse_str(&c.jti).unwrap(),
                        &lease,
                        &requester(),
                        purpose
                    )
                    .unwrap(),
                    c
                );
            }
        }
    }

    #[test]
    fn hosted_reader_applies_published_boolean_rules_and_boat_refusal() {
        let v = fixture();
        for case in v["reader_cases"].as_array().unwrap() {
            let mut raw: serde_json::Value =
                serde_json::from_str(case["claims"].as_str().unwrap()).unwrap();
            let mut base = raw.clone();
            base.as_object_mut().unwrap().remove("cache_write");
            let mut c: Claims = serde_json::from_value(base).unwrap();
            let mut lease = lease(&mut c);
            raw["iat"] = c.iat.into();
            raw["exp"] = c.exp.into();
            // The requester parses a broker-authenticated response; the host,
            // not this reader, verifies the compact token's signature.
            lease.job_token = format!(
                "unused.{}.unused",
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&raw).unwrap())
            );
            let result = claims(
                Uuid::parse_str(&c.jti).unwrap(),
                &lease,
                &requester(),
                Purpose::Run,
            );
            assert_eq!(
                result.is_ok(),
                case["registered_accepts"].as_bool().unwrap()
            );
            if let Ok(c) = result {
                assert_eq!(c.cache_write, Some(false));
            }
        }
        for (name, purpose) in [("run", Purpose::Run), ("attach", Purpose::Attach)] {
            let token = v["boat"][name]["body"]["job_token"].as_str().unwrap();
            let mut c: Claims = serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(token.split('.').nth(1).unwrap())
                    .unwrap(),
            )
            .unwrap();
            for value in [None, Some(false), Some(true)] {
                c.cache_write = value;
                let lease = lease(&mut c);
                let result = claims(
                    Uuid::parse_str(&c.jti).unwrap(),
                    &lease,
                    &requester(),
                    purpose,
                );
                assert_eq!(result.is_ok(), value.is_none());
            }
        }
    }
}
