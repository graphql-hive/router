pub mod authorization;
pub mod cache;
pub mod connectors;
pub mod coprocessor;
pub mod cors;
pub mod csrf;
pub mod defer;
pub mod demand_control;
mod env_overrides;
pub mod error_masking;
mod from_env;
pub mod headers;
pub mod http_server;
pub mod introspection_policy;
pub mod jwt_auth;
pub mod laboratory;
pub mod limits;
pub mod log;
pub mod override_labels;
pub mod override_subgraph_urls;
pub mod persisted_documents;
pub mod primitives;
pub mod query_planner;
pub mod response_extensions;
pub mod schema_from_env;
pub mod storage;
pub mod subscriptions;
pub mod supergraph;
pub mod telemetry;
pub mod traffic_shaping;
pub mod usage_reporting;
pub mod validation;
pub mod websocket;

use config_rs::{builder::DefaultState, Config, ConfigBuilder, File, FileFormat, FileSourceFile};
use envconfig::Envconfig;
pub use humantime_serde;
use ntex::time::Seconds;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::{collections::HashMap, convert::Infallible};

use crate::config::error_masking::ErrorMaskingConfig;
use crate::config::storage::StorageConfigMap;
use crate::config::{
    env_overrides::{EnvVarOverrides, EnvVarOverridesError},
    http_server::HttpServerConfig,
    introspection_policy::IntrospectionPermissionConfig,
    laboratory::LaboratoryConfig,
    log::LoggingConfig,
    override_labels::OverrideLabelsConfig,
    primitives::file_path::with_start_path,
    query_planner::QueryPlannerConfig,
    supergraph::SupergraphSource,
    traffic_shaping::TrafficShapingConfig,
};

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct HiveRouterConfig {
    #[serde(skip)]
    root_directory: PathBuf,

    /// Warnings collected while resolving `from_env` placeholders (e.g. a referenced
    /// environment variable that was not set). Populated after deserialization, since it's
    /// not part of the config file itself; not logged directly because config loading happens
    /// before the tracing subscriber (whose format/level comes from this very config) exists.
    #[serde(skip)]
    from_env_warnings: Vec<String>,

    /// The router logger configuration.
    ///
    /// The router is configured to be mostly silent (`info`) level, and will print only important messages, warnings, and errors.
    #[serde(default)]
    pub log: LoggingConfig,

    /// Configuration for the Hive Laboratory interface.
    #[serde(default)]
    pub laboratory: LaboratoryConfig,

    /// Configuration for the Federation supergraph source. By default, the router will use a local file-based supergraph source (`./supergraph.graphql`).
    /// Each source has a different set of configuration, depending on the source type.
    #[serde(default)]
    #[schemars(extend("type" = "object"))]
    pub supergraph: SupergraphSource,

    /// Query planning configuration.
    #[serde(default)]
    pub query_planner: QueryPlannerConfig,

    /// Configuration for the HTTP server/listener.
    #[serde(default)]
    pub http: HttpServerConfig,

    /// Configuration for the traffic-shaping of the executor. Use these configurations to control how requests are being executed to subgraphs.
    #[serde(default)]
    pub traffic_shaping: TrafficShapingConfig,

    /// Request budgets, base URL overrides, and mapping inputs for Apollo Connectors.
    /// No budgets or source overrides are configured by default.
    #[serde(default)]
    pub connectors: connectors::ConnectorsConfig,

    /// Named event providers available to subscription fields declared with `@eventStream`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub event_providers: HashMap<String, subscriptions::EventProviderConfig>,

    /// Configuration for the headers.
    #[serde(default)]
    pub headers: headers::HeadersConfig,

    /// Configuration for propagating subgraph response's `extensions` to the client.
    #[serde(default)]
    pub response_extensions: response_extensions::ResponseExtensionsConfig,

    /// Configuration for CSRF prevention.
    #[serde(default)]
    pub csrf: csrf::CSRFPreventionConfig,

    /// Configuration for CORS (Cross-Origin Resource Sharing).
    #[serde(default)]
    pub cors: cors::CORSConfig,

    /// Configuration for JWT authentication plugin.
    #[serde(
        default = "jwt_auth::JwtAuthConfig::default",
        skip_serializing_if = "jwt_auth::JwtAuthConfig::is_jwt_auth_disabled"
    )]
    pub jwt: jwt_auth::JwtAuthConfig,

    /// Configuration for overriding subgraph URLs.
    #[serde(default)]
    pub override_subgraph_urls: override_subgraph_urls::OverrideSubgraphUrlsConfig,

    /// Configuration for overriding labels.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub override_labels: OverrideLabelsConfig,

    #[serde(default)]
    pub authorization: authorization::AuthorizationConfig,

    #[serde(default)]
    /// Configuration for checking the limits such as query depth, complexity, etc.
    pub limits: limits::LimitsConfig,

    /// Configuration for request validation.
    #[serde(default)]
    pub validation: validation::ValidationConfig,

    /// Configuration to enable or disable introspection queries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub introspection: Option<IntrospectionPermissionConfig>,

    #[serde(default)]
    pub telemetry: telemetry::TelemetryConfig,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub demand_control: Option<demand_control::DemandControlConfig>,

    /// Configuration for custom plugins
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub plugins: HashMap<String, PluginConfig>,

    /// Configuration for subscriptions.
    #[serde(default)]
    pub subscriptions: subscriptions::SubscriptionsConfig,

    /// Configuration for the `@defer` directive.
    #[serde(default)]
    pub defer: defer::DeferConfig,

    /// Configuration of router's WebSocket server.
    #[serde(default)]
    pub websocket: websocket::WebSocketConfig,

    /// Configuration for persisted documents extraction and resolution.
    #[serde(default)]
    pub persisted_documents: persisted_documents::PersistedDocumentsConfig,

    /// Configuration for coprocessor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coprocessor: Option<coprocessor::CoprocessorConfig>,

    /// Configuration for storage sources.
    ///
    /// Each key is a unique identifier for the storage source, that can later be references in other parts of the config file.
    ///
    /// Example:
    /// ```yaml
    /// storages:
    ///   my-s3:
    ///     type: s3
    ///     bucket: my-bucket
    ///     region: eu-west-1
    /// ```
    #[serde(default, skip_serializing_if = "StorageConfigMap::is_empty")]
    pub storages: StorageConfigMap,

    /// Configuration for error masking.
    #[serde(default)]
    pub error_masking: ErrorMaskingConfig,

    #[serde(default)]
    pub cache: cache::CacheConfig,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct PluginConfig {
    #[serde(default = "default_plugin_enabled")]
    pub enabled: bool,
    #[serde(default = "default_plugin_warn_on_error")]
    pub warn_on_error: bool,
    #[serde(default = "default_plugin_user_config")]
    pub config: serde_json::Value,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            enabled: default_plugin_enabled(),
            warn_on_error: default_plugin_warn_on_error(),
            config: default_plugin_user_config(),
        }
    }
}

pub fn default_plugin_user_config() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

pub fn default_plugin_enabled() -> bool {
    true
}

pub fn default_plugin_warn_on_error() -> bool {
    false
}

impl HiveRouterConfig {
    /// Parses a config from YAML, and says what the environment may change in it.
    ///
    /// - `with_env_overrides`: the environment variable overrides (`PORT`, `LOG_LEVEL`,
    ///   `HIVE_CDN_ENDPOINT` and the others) are applied on top of the config, as they are on a
    ///   config file.
    /// - `with_from_env`: the `from_env` placeholders the config has are replaced with the
    ///   variables they name. When it's off they're left as they're written: a plugin gets the
    ///   placeholder in its config, and a field of the router's own fails to parse.
    ///
    /// With both off, the config is the YAML and nothing else, whatever the environment of the
    /// application, or of a test, holds. Neither flag covers the `env` function of an
    /// expression, which reads a variable when the expression runs.
    pub fn parse_yaml(
        yaml: &str,
        with_env_overrides: bool,
        with_from_env: bool,
    ) -> Result<Self, RouterConfigError> {
        let config_root_path = get_current_dir()?;
        let config = Config::builder().add_source(File::from_str(yaml, FileFormat::Yaml));

        build_config(config, &config_root_path, with_env_overrides, with_from_env)
    }

    pub fn into_static(self) -> &'static HiveRouterConfig {
        Box::leak(Box::new(self))
    }

    /// Warnings collected while resolving `from_env` placeholders.
    /// Since config is loaded before tracing is set up, some warnings may be logged before the
    /// tracing subscriber is set up.
    /// We collect it here so it will be available after tracing is set up.
    pub fn from_env_warnings(&self) -> &[String] {
        &self.from_env_warnings
    }

    pub fn address(&self) -> String {
        format!("{}:{}", self.http.host, self.http.port)
    }

    pub fn host(&self) -> String {
        self.http.host.clone()
    }

    pub fn port(&self) -> u16 {
        self.http.port
    }

    pub fn workers(&self) -> http_server::HttpWorkersConfig {
        self.http.workers
    }

    pub fn keep_alive(&self) -> std::time::Duration {
        self.traffic_shaping.router.keep_alive
    }

    pub fn shutdown_timeout(&self) -> Seconds {
        let secs = self.http.shutdown_timeout.as_secs()
            + u64::from(self.http.shutdown_timeout.subsec_nanos() > 0);

        Seconds(u16::try_from(secs).unwrap_or(u16::MAX))
    }

    pub fn graphql_path(&self) -> &str {
        &self.http.graphql_endpoint
    }

    pub fn websocket_path(&self) -> Option<&str> {
        self.websocket.enabled.then(|| {
            self.websocket
                .path
                .as_ref()
                .map(|p| p.as_str())
                .unwrap_or_else(|| self.graphql_path())
        })
    }

    pub fn callback_conf(&self) -> Option<&subscriptions::CallbackConfig> {
        self.subscriptions.callback.as_ref()
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RouterConfigError {
    #[error("Failed to load configuration: {0}")]
    ConfigLoadError(#[from] config_rs::ConfigError),
    #[error("Failed to apply configuration overrides: {0}")]
    EnvVarOverridesError(#[from] EnvVarOverridesError),
    #[error("Failed to load the environment variables: {0}")]
    EnvVarLoadError(#[from] envconfig::Error),
    #[error("Failed to get the current directory: {0}")]
    CurrentDirError(std::io::Error),
    #[error("Failed to parse the configuration file path: {0}")]
    ConfigPathParseError(Infallible),
}

static DEFAULT_FILE_NAMES: &[&str] = &[
    "router.config.yaml",
    "router.config.yml",
    "router.config.json",
    "router.config.json5",
];

fn get_current_dir() -> Result<PathBuf, RouterConfigError> {
    std::env::current_dir().map_err(RouterConfigError::CurrentDirError)
}

/// Builds the config from its sources. `env_overrides` says whether the environment variable
/// overrides go on top of them, and `from_env` whether the `from_env` placeholders they have
/// are resolved.
fn build_config(
    mut config: ConfigBuilder<DefaultState>,
    config_root_path: &Path,
    env_overrides: bool,
    from_env: bool,
) -> Result<HiveRouterConfig, RouterConfigError> {
    let mut hive_persisted_documents = None;
    if env_overrides {
        let overrides = EnvVarOverrides::init_from_env()?;
        hive_persisted_documents = Some(overrides.hive_persisted_documents());
        config = overrides.apply_overrides(config)?;
    }

    let (mut cfg, from_env_warnings) = with_start_path(config_root_path, || {
        let mut built = config.build()?;
        let from_env_warnings = if from_env {
            from_env::resolve_from_env_placeholders(&mut built.cache)
        } else {
            Vec::new()
        };
        let cfg = built.try_deserialize::<HiveRouterConfig>()?;
        Ok::<_, config_rs::ConfigError>((cfg, from_env_warnings))
    })?;

    if let Some(overrides) = hive_persisted_documents {
        overrides.apply(&mut cfg.persisted_documents);
    }
    cfg.from_env_warnings = from_env_warnings;

    Ok(cfg)
}

pub fn load_config(
    overide_config_path: Option<String>,
) -> Result<HiveRouterConfig, RouterConfigError> {
    let mut config = Config::builder();
    let mut config_root_path = get_current_dir()?;

    if let Some(path_str) = overide_config_path {
        let path_buf = path_str
            .parse::<std::path::PathBuf>()
            .map_err(RouterConfigError::ConfigPathParseError)?;
        let path_dupe = path_buf.clone();
        let parent_dir = path_dupe.parent().unwrap();
        let as_file: File<FileSourceFile, _> = path_buf.into();

        config = config.add_source(as_file.required(true));
        config_root_path = config_root_path.join(parent_dir);
    } else {
        for name in DEFAULT_FILE_NAMES {
            config = config.add_source(File::with_name(name).required(false));
        }
    }

    let mut base_cfg = build_config(config, &config_root_path, true, true)?;
    base_cfg.root_directory = config_root_path;

    Ok(base_cfg)
}

/// Parses a config from YAML, with the environment variable overrides (`PORT`, `LOG_LEVEL`,
/// `HIVE_CDN_ENDPOINT` and the others) applied on top of it, as they are on a config file, and
/// its `from_env` placeholders resolved. [`HiveRouterConfig::parse_yaml`] can turn either off.
pub fn parse_yaml_config(config_raw: String) -> Result<HiveRouterConfig, RouterConfigError> {
    HiveRouterConfig::parse_yaml(&config_raw, true, true)
}

#[cfg(test)]
mod connector_config_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn connector_settings_keep_dotted_keys_and_json_values() {
        let config = parse_yaml_config(
            r#"
connectors:
  max_requests_per_operation_per_source: 10
  sources:
    Store.rest:
      override_url: https://store.example/api?version=2
      "$config":
        Auth.Token: { from_env: HOME }
        flags: [true, 3, null, { Mode: preview }]
    'warehouse.rest':
      max_requests_per_operation: 0
limits:
  connector:
    all: { http_max_response_size: 1MiB }
    sources:
      Store.rest: { http_max_response_size: 512B }
traffic_shaping:
  connector:
    sources:
      Store.rest: { request_timeout: 200ms }
headers:
  connector:
    sources:
      Store.rest:
        request: [{ insert: { name: x-router, value: hive } }]
"#
            .into(),
        )
        .unwrap();
        assert_eq!(
            serde_json::Value::Object(
                config.connectors.sources.0["Store.rest"]
                    .mapping_config
                    .clone()
            ),
            json!({"Auth.Token": std::env::var("HOME").unwrap(), "flags": [true, 3, null, {"Mode": "preview"}]})
        );
        assert_eq!(
            config.connectors.sources.0["warehouse.rest"].max_requests_per_operation,
            Some(0)
        );
        assert!(config.limits.connector.sources.0.contains_key("Store.rest"));
        assert!(config
            .traffic_shaping
            .connector
            .sources
            .0
            .contains_key("Store.rest"));
        assert_eq!(
            config.headers.connector.sources.0["Store.rest"]
                .request
                .len(),
            1
        );
    }

    #[test]
    fn connector_aws_signing_loads_static_credentials_from_env_and_accepts_default_chain() {
        use connectors::AwsSigV4Credentials;

        let config = parse_yaml_config(
            r#"
connectors:
  sources:
    'store.dynamodb':
      aws_sig_v4:
        region: us-east-1
        service_name: dynamodb
        credentials:
          type: static
          access_key_id: AKIDEXAMPLE
          secret_access_key: { from_env: HOME }
          session_token: example-session-token
    'app.lambda':
      aws_sig_v4:
        region: us-west-2
        service_name: lambda
        credentials: { type: default_chain }
"#
            .into(),
        )
        .unwrap();
        let dynamodb = config.connectors.sources.0["store.dynamodb"]
            .aws_sig_v4
            .as_ref()
            .unwrap();
        assert!(
            matches!(&dynamodb.credentials, AwsSigV4Credentials::Static {
            access_key_id,
            secret_access_key,
            session_token: Some(token),
        } if access_key_id == "AKIDEXAMPLE" && secret_access_key == &std::env::var("HOME").unwrap() && token == "example-session-token")
        );
        assert!(!format!("{dynamodb:?}").contains("example-session-token"));
        let lambda = config.connectors.sources.0["app.lambda"]
            .aws_sig_v4
            .as_ref()
            .unwrap();
        assert_eq!(lambda.region, "us-west-2");
        assert_eq!(lambda.service_name, "lambda");
        assert!(matches!(
            lambda.credentials,
            AwsSigV4Credentials::DefaultChain {}
        ));
    }

    #[test]
    fn connector_aws_signing_rejects_invalid_config() {
        for (region, credentials) in [
            ("us-east-1", "{ type: static, access_key_id: AKIDEXAMPLE }"),
            (
                "us-east-1",
                "{ type: default_chain, access_key_id: AKIDEXAMPLE }",
            ),
            (
                "us-east-1",
                "{ access_key_id: AKIDEXAMPLE, secret_access_key: example }",
            ),
            ("'us-east-1/extra'", "{ type: default_chain }"),
        ] {
            let yaml = format!("connectors:\n  sources:\n    'store.rest':\n      aws_sig_v4:\n        region: {region}\n        service_name: dynamodb\n        credentials: {credentials}\n");
            assert!(parse_yaml_config(yaml).is_err(), "{region}, {credentials}");
        }
    }

    #[test]
    fn connector_settings_reject_invalid_shapes() {
        let error = parse_yaml_config("connectors: { sources: { store: {} } }".into()).unwrap_err();
        assert!(error
            .to_string()
            .contains("invalid connector source key \"store\""));

        for yaml in [
            "connectors: { sources: { 'store.rest': { '$config': [] } } }",
            "connectors: { sources: { 'store.rest': { max_requests_per_operation: -1 } } }",
            "connectors: { sources: { 'store.rest': { override_url: 'https://example.test/%2e%2e/key' } } }",
            "headers: { connector: { all: { response: [] } } }",
            "traffic_shaping: { connector: { all: { request_timeout: 1s } } }",
            "limits: { connector: { all: { max_request_body_size: 2MiB } } }",
        ] {
            assert!(parse_yaml_config(yaml.into()).is_err(), "{yaml}");
        }
    }
}

#[cfg(test)]
mod plugin_config_from_env_tests {
    use super::*;

    // The plugin system hands plugins `plugins.<name>.config` as an opaque `serde_json::Value`
    // (see `PluginConfig`) - it never gets its own `Deserialize` impl at this layer, since each
    // plugin defines its own config shape independently. `from_env` resolution runs once over
    // the whole `config_rs::Value` tree before that split happens, so it should apply just as well
    // inside a plugin's arbitrary config blob as it does for any statically-typed field.

    #[test]
    fn resolves_from_env_placeholders_nested_inside_plugin_config() {
        unsafe { std::env::set_var("FROM_ENV_PLUGIN_TEST", "resolved-value") };

        let yaml = r#"
plugins:
  my_plugin:
    config:
      nested:
        from_env: FROM_ENV_PLUGIN_TEST
      untouched: literal
      list:
        - a
        - from_env: FROM_ENV_PLUGIN_TEST
"#;
        let config = parse_yaml_config(yaml.to_string()).unwrap();
        let plugin = config.plugins.get("my_plugin").unwrap();

        assert_eq!(plugin.config["nested"], serde_json::json!("resolved-value"));
        assert_eq!(plugin.config["untouched"], serde_json::json!("literal"));
        assert_eq!(
            plugin.config["list"],
            serde_json::json!(["a", "resolved-value"])
        );

        unsafe { std::env::remove_var("FROM_ENV_PLUGIN_TEST") };
    }

    #[test]
    fn missing_env_var_inside_plugin_config_just_omits_the_key() {
        unsafe { std::env::remove_var("FROM_ENV_PLUGIN_TEST_MISSING") };

        let yaml = r#"
plugins:
  my_plugin:
    config:
      nested:
        from_env: FROM_ENV_PLUGIN_TEST_MISSING
      untouched: literal
"#;
        let config = parse_yaml_config(yaml.to_string()).unwrap();
        let plugin = config.plugins.get("my_plugin").unwrap();

        // A plugin's config is a bare `serde_json::Value`, not a struct with `#[serde(default)]`
        // fields, so there's no "fall back to a default" here - the key is just absent, same as
        // if the user never wrote it in the YAML at all.
        assert!(plugin.config.get("nested").is_none());
        assert_eq!(plugin.config["untouched"], serde_json::json!("literal"));
        assert_eq!(config.from_env_warnings().len(), 1);
        assert!(config.from_env_warnings()[0].contains("FROM_ENV_PLUGIN_TEST_MISSING"));
    }
}

#[cfg(test)]
mod parse_yaml_config_env_tests {
    use super::*;
    use crate::config::persisted_documents::{
        PersistedDocumentsHiveStorageConfig, PersistedDocumentsStorageConfig,
    };
    use crate::config::supergraph::SupergraphSource;
    use crate::pipeline::persisted_documents::resolve::hive::{HiveCDNResolver, HiveResolverError};

    fn hive_documents(config: &HiveRouterConfig) -> &PersistedDocumentsHiveStorageConfig {
        match &config.persisted_documents.storage {
            Some(PersistedDocumentsStorageConfig::Hive { config }) => config,
            other => panic!("unexpected persisted documents storage: {other:?}"),
        }
    }

    // One test: the environment is the process's, so tests that change it would get in each
    // other's way.
    #[test]
    fn env_overrides_apply_only_when_asked_for() {
        let supergraph = concat!(env!("CARGO_MANIFEST_DIR"), "/fixture/supergraph.graphql");
        let config_with_a_file_supergraph =
            format!("supergraph:\n  source: file\n  path: {supergraph}\n");
        let config_with_a_placeholder = r#"
plugins:
  my_plugin:
    config:
      value:
        from_env: PARSE_YAML_CONFIG_ENV_TEST
"#;
        let hive_documents_storage =
            "persisted_documents:\n  enabled: true\n  storage:\n    type: hive\n";
        let config_with_hive_documents =
            format!("{config_with_a_file_supergraph}{hive_documents_storage}");
        let hive_documents_of_its_own = format!(
            "{hive_documents_storage}    endpoint: https://documents.example.com\n    key: its-own-key\n"
        );
        let config_with_hive_documents_of_its_own =
            format!("{config_with_a_file_supergraph}{hive_documents_of_its_own}");

        // what the environment of an application may hold, for something else it runs
        unsafe {
            std::env::set_var("HIVE_CDN_ENDPOINT", "https://cdn.example.com/supergraph");
            std::env::set_var("HIVE_CDN_KEY", "a-key");
            std::env::set_var("PARSE_YAML_CONFIG_ENV_TEST", "resolved-value");
        }
        let with_overrides = parse_yaml_config(String::new());
        let without_overrides =
            HiveRouterConfig::parse_yaml(&config_with_a_file_supergraph, false, true);
        let placeholder = HiveRouterConfig::parse_yaml(config_with_a_placeholder, false, true);
        let placeholder_as_written =
            HiveRouterConfig::parse_yaml(config_with_a_placeholder, false, false);
        let overrides_and_placeholder_as_written =
            HiveRouterConfig::parse_yaml(config_with_a_placeholder, true, false);
        let own_field_with_a_placeholder = HiveRouterConfig::parse_yaml(
            "supergraph:\n  source: file\n  path:\n    from_env: PARSE_YAML_CONFIG_ENV_TEST\n",
            false,
            false,
        );
        // no supergraph of its own: with the overrides, the variables make it a Hive one
        let documents_with_overrides = parse_yaml_config(hive_documents_of_its_own);
        let documents_without_overrides =
            HiveRouterConfig::parse_yaml(&config_with_hive_documents_of_its_own, false, true);
        // built while the variables are still set: it reads nothing but the config
        let documents_resolver_without_overrides =
            HiveRouterConfig::parse_yaml(&config_with_hive_documents, false, true).map(|config| {
                HiveCDNResolver::from_storage_config(hive_documents(&config))
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            });
        unsafe {
            std::env::remove_var("HIVE_CDN_ENDPOINT");
            std::env::remove_var("HIVE_CDN_KEY");
            std::env::remove_var("PARSE_YAML_CONFIG_ENV_TEST");
        }

        let config = with_overrides.expect("the overrides apply");
        assert!(
            matches!(config.supergraph, SupergraphSource::HiveConsole { .. }),
            "unexpected supergraph source: {:?}",
            config.supergraph
        );

        let config = without_overrides.expect("the config is read as it's written");
        match &config.supergraph {
            SupergraphSource::File { path, .. } => {
                assert_eq!(
                    path.as_ref().map(|path| path.absolute.as_str()),
                    Some(supergraph)
                );
            }
            other => panic!("unexpected supergraph source: {other:?}"),
        }

        // the config asks for this one itself
        let config = placeholder.expect("the placeholder resolves");
        assert_eq!(
            config.plugins["my_plugin"].config["value"],
            serde_json::json!("resolved-value")
        );

        // with the placeholders off, the variable is set and still isn't read
        let as_written = serde_json::json!({ "from_env": "PARSE_YAML_CONFIG_ENV_TEST" });
        let config = placeholder_as_written.expect("a plugin's config is taken as it's written");
        assert_eq!(config.plugins["my_plugin"].config["value"], as_written);
        assert!(config.from_env_warnings().is_empty());

        // the two are independent: the overrides apply, the placeholder stays
        let config = overrides_and_placeholder_as_written.expect("the overrides apply");
        assert!(matches!(
            config.supergraph,
            SupergraphSource::HiveConsole { .. }
        ));
        assert_eq!(config.plugins["my_plugin"].config["value"], as_written);

        // a field of the router's own can't hold a placeholder that isn't resolved
        let error = own_field_with_a_placeholder
            .expect_err("a path isn't a placeholder")
            .to_string();
        assert_eq!(
            error,
            "Failed to load configuration: invalid type: map, expected a string representing a file path for key `supergraph`"
        );

        // nothing past the parser reads the variables either
        assert_eq!(
            documents_resolver_without_overrides.expect("the config is read as it's written"),
            Err(HiveResolverError::MissingEndpoint.to_string())
        );

        // persisted documents kept in Hive take the same two variables
        let config = documents_with_overrides.expect("the overrides apply");
        let documents = hive_documents(&config);
        assert_eq!(
            documents
                .endpoint
                .as_ref()
                .map(|endpoint| endpoint.values()),
            Some(["https://cdn.example.com/supergraph".to_string()].as_slice())
        );
        assert_eq!(documents.key.as_deref(), Some("a-key"));

        let config = documents_without_overrides.expect("the config is read as it's written");
        let documents = hive_documents(&config);
        assert_eq!(
            documents
                .endpoint
                .as_ref()
                .map(|endpoint| endpoint.values()),
            Some(["https://documents.example.com".to_string()].as_slice())
        );
        assert_eq!(documents.key.as_deref(), Some("its-own-key"));
    }
}
