//! Stands in for the SSH tunnel on Windows until it works there: overflow
//! machines are never reached, and builds use CortexKit's own servers only.
use super::{placement::Lease, Error};
use crate::transport::Duplex;
use ed25519_dalek::SigningKey;
use motor_protocol::Uuid;

// The variant is made only where the tunnel exists.
const _: Error = Error::SshKey;

pub(super) async fn connect(
    _: Uuid,
    _lease: &Lease,
    _: &SigningKey,
) -> Result<Box<dyn Duplex>, Error> {
    // Tests reach the machine's runner without a tunnel.
    #[cfg(test)]
    if let Some(port) = _lease.runner_port {
        return tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .map(|stream| Box::new(stream) as Box<dyn Duplex>)
            .map_err(|_| Error::Connect);
    }
    Err(Error::Connect)
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::atomic::{AtomicU16, Ordering};

    /// Stands in for an SSH server; see `connect` above.
    pub(crate) struct Sshd {
        pub(crate) endpoint: String,
        pub(crate) host_key: String,
        pub(crate) user: String,
    }
    static NEXT: AtomicU16 = AtomicU16::new(1);
    impl Sshd {
        pub(crate) async fn new() -> Self {
            let key =
                ssh_key::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519)
                    .unwrap();
            Self {
                endpoint: format!("127.0.0.1:{}", NEXT.fetch_add(1, Ordering::Relaxed)),
                host_key: key.public_key().to_openssh().unwrap(),
                user: "test".into(),
            }
        }
        pub(crate) fn authorize_public(&self, _: &motor_lease::RequesterJwk, _: u16) {}
    }
}
