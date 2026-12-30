use crate::config::RouterConfigError;
use crate::executor::executors::error::TlsCertificatesError;

use crate::{
    jwt::jwks_manager::JwksSourceError, plugins::registry::PluginRegistryError,
    schema_state::SupergraphManagerError, shared_state::SharedStateError,
    storage::error::StorageError, telemetry::TelemetryInitError,
};

#[derive(Debug, thiserror::Error)]
pub enum RouterInitError {
    #[error(transparent)]
    RouterConfigError(#[from] RouterConfigError),
    #[error(transparent)]
    SupergraphManagerError(#[from] SupergraphManagerError),
    #[error("Failed to bind HTTP server to address: {0}. Error: {1}")]
    HttpServerBindError(String, std::io::Error),
    #[error("Failed to bind HTTP callback server to address: {0}. Error: {1}")]
    HttpCallbackServerBindError(String, std::io::Error),
    #[error("Failed to start HTTP server: {0}")]
    HttpServerStartError(std::io::Error),
    #[error(transparent)]
    JwksSourceError(#[from] JwksSourceError),
    #[error(transparent)]
    SharedStateError(#[from] SharedStateError),
    #[error(transparent)]
    TelemetryInitError(#[from] TelemetryInitError),
    #[error(transparent)]
    PluginRegistryError(#[from] PluginRegistryError),
    #[error("Endpoints of '{endpoint_name_one}' and '{endpoint_name_two}' cannot both use the same endpoint: {endpoint}")]
    EndpointConflict {
        endpoint_name_one: String,
        endpoint_name_two: String,
        endpoint: String,
    },
    #[error(transparent)]
    TlsCertificatesError(#[from] TlsCertificatesError),
    #[error(transparent)]
    StorageError(#[from] StorageError),
    #[error(transparent)]
    ResponseCacheError(#[from] crate::response_cache::ResponseCacheError),
    #[error("no rustls crypto provider is installed for the process: call `hive_router::init_rustls_crypto_provider()`, or install another one, before `router_entrypoint`")]
    NoCryptoProvider,
}
