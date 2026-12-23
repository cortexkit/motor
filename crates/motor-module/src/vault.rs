use cortexkit_claustrum_client::{
    ClaustrumCredentialResolver, CredentialResolverError, CredentialResolverFuture, ModuleSecret,
    ModuleSecretError, ModuleSecretSummary, ModuleSecretWritten, Secret,
};
use serde_json::json;
use std::{path::PathBuf, sync::Arc};
use subc_protocol::provider_declarations::ProviderDeclarations;

pub(crate) mod startup;

/// The credential vault's module id.
pub(crate) const MODULE_ID: &str = "claustrum";

/// The one vault permission ck-motor needs, declared in its manifest so the
/// vault grants it on a computer where nobody has granted it by hand: account
/// bearers for the runner broker. The `module_secret.*` operations below need
/// no grant, because the vault keeps each module's own secrets apart by the
/// identity the daemon attests for the caller.
///
/// The vault refuses an entry with any other member.
pub(crate) fn declarations() -> ProviderDeclarations {
    let serde_json::Value::Object(entry) = json!({
        "v": 1,
        "grants": [{
            "audience": crate::hosted::account::AUDIENCE,
            "operation": "account_token",
        }],
    }) else {
        unreachable!("the declaration is an object literal")
    };
    ProviderDeclarations::from([(MODULE_ID.into(), entry)])
}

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
    /// Until when a refusal can mean the vault hasn't recognised ck-motor yet.
    /// `None` makes every refusal final.
    fn starting_until(&self) -> Option<tokio::time::Instant> {
        None
    }
}

/// Opens the vault connection only when hosted placement needs it.
pub struct VaultResolver {
    connection: PathBuf,
    resolver: tokio::sync::Mutex<Option<Arc<ClaustrumCredentialResolver>>>,
    starting_until: tokio::time::Instant,
}

impl VaultResolver {
    pub fn new(connection: PathBuf) -> Self {
        Self {
            connection,
            resolver: tokio::sync::Mutex::new(None),
            starting_until: tokio::time::Instant::now() + startup::WINDOW,
        }
    }

    async fn resolver(&self) -> Result<Arc<ClaustrumCredentialResolver>, CredentialResolverError> {
        let mut current = self.resolver.lock().await;
        if let Some(resolver) = current.as_ref() {
            return Ok(resolver.clone());
        }
        // Serving enables SDK proof that the caller is this supervised
        // module before jobs reach this lazy consumer. An identity
        // override would conflict with that connection-bound proof.
        let consumer = subc_client_rs::SubcConsumer::connect(&self.connection, Default::default())
            .await
            .map_err(|_| CredentialResolverError::unavailable())?;
        let resolver = Arc::new(ClaustrumCredentialResolver::with_consumer(Arc::new(
            consumer,
        )));
        *current = Some(resolver.clone());
        Ok(resolver)
    }

    /// Drops the connection after a refusal, so the next request opens a new
    /// one. The daemon settles who the caller is when a connection opens, so a
    /// connection from before it recognised ck-motor is refused for good.
    async fn settle<T>(
        &self,
        used: Arc<ClaustrumCredentialResolver>,
        result: Result<T, ModuleSecretError>,
    ) -> Result<T, ModuleSecretError> {
        if matches!(result, Err(ModuleSecretError::Other(_))) {
            let mut current = self.resolver.lock().await;
            if current
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &used))
            {
                *current = None;
            }
        }
        result
    }
}

impl ModuleSecrets for VaultResolver {
    fn get(
        &self,
        name: &str,
    ) -> CredentialResolverFuture<'_, Result<ModuleSecret, ModuleSecretError>> {
        let name = name.to_owned();
        Box::pin(async move {
            let resolver = self.resolver().await?;
            let result = resolver.module_secret_get(&name).await;
            self.settle(resolver, result).await
        })
    }
    fn list(
        &self,
    ) -> CredentialResolverFuture<'_, Result<Vec<ModuleSecretSummary>, ModuleSecretError>> {
        Box::pin(async move {
            let resolver = self.resolver().await?;
            let result = resolver.module_secret_list().await;
            self.settle(resolver, result).await
        })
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
            let resolver = self.resolver().await?;
            let result = resolver
                .module_secret_put(&name, value, expected_version, protected)
                .await;
            self.settle(resolver, result).await
        })
    }
    fn starting_until(&self) -> Option<tokio::time::Instant> {
        Some(self.starting_until)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_protocol::manifest::validate_hello_provider_declarations;

    #[test]
    fn every_manifest_declares_only_the_runner_account_token() {
        let config = crate::Config::default();
        for manifest in [
            crate::module::manifest("motor"),
            crate::module::manifest_with_config("motor", &config),
        ] {
            let mut hello = json!({ "manifest": manifest });
            assert_eq!(
                hello["manifest"]["provider_declarations"],
                json!({"claustrum": {
                    "v": 1,
                    "grants": [{"audience": "cortexkit-runners", "operation": "account_token"}],
                }})
            );
            validate_hello_provider_declarations(&hello).unwrap();

            // The same HELLO with a malformed entry must not pass.
            hello["manifest"]["provider_declarations"]["claustrum"] = json!([]);
            let error = validate_hello_provider_declarations(&hello).unwrap_err();
            assert_eq!(error.code(), "invalid_provider_declarations");
        }
    }

    #[tokio::test]
    async fn failed_consumer_opens_are_not_cached_for_hosted_secrets() {
        let root = cortexkit_test_support::ScratchDir::new("vault-consumer-open");
        let resolver = VaultResolver::new(root.join("missing-connection"));
        for _ in 0..2 {
            assert!(resolver.resolver.lock().await.is_none());
            assert!(resolver.get("hosted-salt").await.is_err());
        }
        assert!(resolver.resolver.lock().await.is_none());
    }

    #[tokio::test]
    async fn a_refused_connection_is_replaced_before_the_next_request() {
        use crate::hosted::account::wire_tests::{accept, daemon, response};
        let (listener, connection, path) = daemon().await;
        let serving = tokio::spawn(async move {
            let mut open = Vec::new();
            for reply in [
                json!({"error": {"code": "not_found", "class": "permanent"}}),
                json!({"name": "hosted-salt", "version": 1, "protected": true, "value": "BwcH"}),
            ] {
                let (mut stream, route) = accept(&listener, &connection).await;
                response(
                    &mut stream,
                    &route,
                    json!({"op":"route.open", "route_channel":7, "route_epoch":1}),
                )
                .await;
                let request = subc_transport::read_frame(&mut stream)
                    .await
                    .unwrap()
                    .unwrap();
                response(&mut stream, &request, json!({ "result": reply })).await;
                // The old connection stays open: only a new one may be used.
                open.push(stream);
            }
            open
        });
        let resolver = VaultResolver::new(path);
        assert!(resolver.starting_until().is_some());
        assert!(resolver.get("hosted-salt").await.is_err());
        let secret = resolver.get("hosted-salt").await.unwrap();
        assert_eq!(secret.value.expose(), &[7, 7, 7]);
        serving.await.unwrap();
    }
}
