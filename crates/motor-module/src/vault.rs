use cortexkit_claustrum_client::{
    ClaustrumCredentialResolver, CredentialResolverError, CredentialResolverFuture, ModuleSecret,
    ModuleSecretError, ModuleSecretSummary, ModuleSecretWritten, Secret,
};
use std::{path::PathBuf, sync::Arc};

/// The module-private vault operations needed by hosted placement.
pub trait ModuleSecrets: Send + Sync {
    fn get(
        &self,
        name: &str,
    ) -> CredentialResolverFuture<'_, Result<ModuleSecret, ModuleSecretError>>;
    fn list(
        &self,
    ) -> CredentialResolverFuture<'_, Result<Vec<ModuleSecretSummary>, ModuleSecretError>>;
    fn put(
        &self,
        name: &str,
        value: Secret<Vec<u8>>,
        expected_version: Option<u64>,
        protected: Option<bool>,
    ) -> CredentialResolverFuture<'_, Result<ModuleSecretWritten, ModuleSecretError>>;
}

/// Opens the vault connection only when hosted placement needs it.
pub struct VaultResolver {
    connection: PathBuf,
    resolver: tokio::sync::OnceCell<ClaustrumCredentialResolver>,
}

impl VaultResolver {
    pub fn new(connection: PathBuf) -> Self {
        Self {
            connection,
            resolver: tokio::sync::OnceCell::new(),
        }
    }

    async fn resolver(&self) -> Result<&ClaustrumCredentialResolver, CredentialResolverError> {
        self.resolver
            .get_or_try_init(|| async {
                // Serving enables SDK proof that the caller is this supervised
                // module before jobs reach this lazy consumer. An identity
                // override would conflict with that connection-bound proof.
                let consumer =
                    subc_client_rs::SubcConsumer::connect(&self.connection, Default::default())
                        .await
                        .map_err(|_| CredentialResolverError::unavailable())?;
                Ok(ClaustrumCredentialResolver::with_consumer(Arc::new(
                    consumer,
                )))
            })
            .await
    }
}

impl ModuleSecrets for VaultResolver {
    fn get(
        &self,
        name: &str,
    ) -> CredentialResolverFuture<'_, Result<ModuleSecret, ModuleSecretError>> {
        let name = name.to_owned();
        Box::pin(async move { self.resolver().await?.module_secret_get(&name).await })
    }
    fn list(
        &self,
    ) -> CredentialResolverFuture<'_, Result<Vec<ModuleSecretSummary>, ModuleSecretError>> {
        Box::pin(async move { self.resolver().await?.module_secret_list().await })
    }
    fn put(
        &self,
        name: &str,
        value: Secret<Vec<u8>>,
        expected_version: Option<u64>,
        protected: Option<bool>,
    ) -> CredentialResolverFuture<'_, Result<ModuleSecretWritten, ModuleSecretError>> {
        let name = name.to_owned();
        Box::pin(async move {
            self.resolver()
                .await?
                .module_secret_put(&name, value, expected_version, protected)
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_consumer_opens_are_not_cached_for_hosted_secrets() {
        let root = cortexkit_test_support::ScratchDir::new("vault-consumer-open");
        let resolver = VaultResolver::new(root.join("missing-connection"));
        for _ in 0..2 {
            assert!(!resolver.resolver.initialized());
            assert!(resolver.get("hosted-salt").await.is_err());
        }
        assert!(!resolver.resolver.initialized());
    }
}
