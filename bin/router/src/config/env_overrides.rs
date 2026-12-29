use config_rs::{builder::BuilderState, ConfigBuilder, ConfigError};
use envconfig::Envconfig;
use tracing::debug;

use crate::config::log::{LogFormat, LogLevel};
use crate::config::persisted_documents::{
    PersistedDocumentsConfig, PersistedDocumentsStorageConfig,
};
use crate::config::primitives::single_or_multiple::SingleOrMultiple;

#[derive(Default, Envconfig)]
#[non_exhaustive]
pub struct EnvVarOverrides {
    // Logger overrides
    #[envconfig(from = "LOG_LEVEL")]
    pub log_level: Option<LogLevel>,
    #[envconfig(from = "LOG_FORMAT")]
    pub log_format: Option<LogFormat>,
    #[envconfig(from = "LOG_FILTER")]
    pub log_filter: Option<String>,
    #[envconfig(from = "LOG_INTERNALS")]
    pub log_internals: Option<bool>,

    // Laboratory overrides
    #[envconfig(from = "LABORATORY_ENABLED")]
    pub laboratory_enabled: Option<bool>,

    // WebSocket overrides
    #[envconfig(from = "WEBSOCKET_ENABLED")]
    pub websocket_enabled: Option<bool>,

    // Subscriptions overrides
    #[envconfig(from = "SUBSCRIPTIONS_ENABLED")]
    pub subscriptions_enabled: Option<bool>,

    // HTTP overrides
    #[envconfig(from = "PORT")]
    pub http_port: Option<u64>,
    #[envconfig(from = "HOST")]
    pub http_host: Option<String>,
    #[envconfig(from = "ROUTER_HTTP_WORKERS")]
    pub http_workers: Option<String>,
    #[envconfig(from = "ROUTER_HTTP_AFFINITY")]
    pub http_affinity: Option<String>,
    #[envconfig(from = "ROUTER_HTTP_KEEP_ALIVE")]
    pub http_keep_alive: Option<String>,
    #[envconfig(from = "ROUTER_HTTP_SHUTDOWN_TIMEOUT")]
    pub http_shutdown_timeout: Option<String>,

    // Traffic shaping overrides
    #[envconfig(from = "ROUTER_TRAFFIC_SHAPING_ENTITY_REUSE")]
    pub traffic_shaping_entity_reuse: Option<bool>,

    // Cache overrides
    #[envconfig(from = "ROUTER_CACHE_PLUGIN_SUPERGRAPH_RUNTIMES")]
    pub plugin_supergraph_runtimes: Option<u64>,

    // Supergraph overrides
    #[envconfig(from = "SUPERGRAPH_FILE_PATH")]
    pub supergraph_file_path: Option<String>,
    #[envconfig(from = "HIVE_CDN_ENDPOINT")]
    pub hive_console_cdn_endpoint: Option<String>,
    #[envconfig(from = "HIVE_CDN_KEY")]
    pub hive_console_cdn_key: Option<String>,
    #[envconfig(from = "HIVE_CDN_POLL_INTERVAL")]
    pub hive_console_cdn_poll_interval: Option<String>,
    #[envconfig(from = "APOLLO_KEY")]
    pub apollo_key: Option<String>,
    #[envconfig(from = "APOLLO_GRAPH_REF")]
    pub apollo_graph_ref: Option<String>,
    #[envconfig(from = "APOLLO_UPLINK_ENDPOINTS")]
    pub apollo_uplink_endpoints: Option<String>,
    #[envconfig(from = "HIVE_ACCESS_TOKEN")]
    pub hive_access_token: Option<String>,
    #[envconfig(from = "HIVE_TARGET")]
    pub hive_target: Option<String>,
    #[envconfig(from = "HIVE_TRACING_ENABLED")]
    pub hive_tracing_enabled: Option<bool>,
    #[envconfig(from = "HIVE_USAGE_REPORTING_ENABLED")]
    pub hive_usage_reporting_enabled: Option<bool>,

    // Tracing overrides
    #[envconfig(from = "TELEMETRY_TRACING_SAMPLING_RATE")]
    pub tracing_sampling_rate: Option<f64>,

    // Query planner overrides
    #[envconfig(from = "QUERY_PLANNER_EXPERIMENTAL_ABSTRACT_TYPE_FOLDING")]
    pub query_planner_experimental_abstract_type_folding: Option<bool>,

    // Error masking
    #[envconfig(from = "DISABLE_SUBGRAPH_ERROR_MASKING")]
    pub disable_subgraph_error_masking: Option<bool>,

    // Validation overrides. A string, not a bool, as it has always accepted `1` too.
    #[envconfig(from = "ROUTER_DISABLE_INT_VALUE_RANGE_VALIDATION")]
    pub disable_int_value_range_validation: Option<String>,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EnvVarOverridesError {
    #[error("Failed to override configuration: {0}")]
    FailedToOverrideConfig(#[from] ConfigError),
    #[error("Cannot override supergraph source due to conflict: SUPERGRAPH_FILE_PATH, HIVE_CDN_ENDPOINT and APOLLO_KEY cannot be used together")]
    ConflictingSupergraphSource,
    #[error("Missing required environment variable: {0}")]
    MissingRequiredEnvVar(&'static str),
}

const CONFIG_LOGGING_TARGET: &str = "router::config";

/// What `HIVE_CDN_ENDPOINT` and `HIVE_CDN_KEY` set for persisted documents kept in Hive.
///
/// It's applied to the parsed config and not to its sources, as only the parsed config says
/// which storage the documents are in.
#[derive(Default)]
pub(crate) struct HivePersistedDocumentsOverrides {
    endpoint: Option<String>,
    key: Option<String>,
}

impl HivePersistedDocumentsOverrides {
    pub(crate) fn apply(self, config: &mut PersistedDocumentsConfig) {
        let Some(PersistedDocumentsStorageConfig::Hive { config }) = &mut config.storage else {
            return;
        };

        // a variable that is set but holds nothing leaves the config as it is
        let mut endpoints: Vec<String> = self
            .endpoint
            .iter()
            .flat_map(|endpoints| endpoints.split(','))
            .map(str::trim)
            .filter(|endpoint| !endpoint.is_empty())
            .map(str::to_string)
            .collect();
        if endpoints.len() > 1 {
            debug!(target: CONFIG_LOGGING_TARGET, value = ?endpoints, "overriding 'persisted_documents.storage.endpoint'");
            config.endpoint = Some(SingleOrMultiple::Multiple(endpoints));
        } else if let Some(endpoint) = endpoints.pop() {
            debug!(target: CONFIG_LOGGING_TARGET, value = endpoint, "overriding 'persisted_documents.storage.endpoint'");
            config.endpoint = Some(SingleOrMultiple::Single(endpoint));
        }

        if let Some(key) = self.key.filter(|key| !key.trim().is_empty()) {
            debug!(target: CONFIG_LOGGING_TARGET, "overriding 'persisted_documents.storage.key'");
            config.key = Some(key);
        }
    }
}

impl EnvVarOverrides {
    /// Taken before [`Self::apply_overrides`], which moves the two variables into the supergraph.
    pub(crate) fn hive_persisted_documents(&self) -> HivePersistedDocumentsOverrides {
        HivePersistedDocumentsOverrides {
            endpoint: self.hive_console_cdn_endpoint.clone(),
            key: self.hive_console_cdn_key.clone(),
        }
    }

    pub fn apply_overrides<T: BuilderState>(
        mut self,
        mut config: ConfigBuilder<T>,
    ) -> Result<ConfigBuilder<T>, EnvVarOverridesError> {
        if let Some(log_level) = self.log_level.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = ?log_level, "overriding 'log.level'");
            config = config.set_override("log.level", log_level.as_str())?;
        }
        if let Some(log_format) = self.log_format.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = ?log_format, "overriding 'log.format'");
            config = config.set_override("log.format", log_format.as_str())?;
        }
        if let Some(log_filter) = self.log_filter.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = ?log_filter, "overriding 'log.filter'");
            config = config.set_override("log.filter", log_filter)?;
        }
        if let Some(log_internals) = self.log_internals.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = log_internals, "overriding 'log.log_internals'");
            config = config.set_override("log.log_internals", log_internals)?;
        }

        if let Some(http_port) = self.http_port.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = http_port, "overriding 'http.port'");
            config = config.set_override("http.port", http_port)?;
        }

        if let Some(http_host) = self.http_host.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = http_host, "overriding 'http.host'");
            config = config.set_override("http.host", http_host)?;
        }

        if let Some(http_workers) = self.http_workers.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = http_workers, "overriding 'http.workers'");
            // passed through as a string; `HttpWorkersConfig` accepts numeric strings as well as
            // `cpuset` and `container`, and rejects `0`.
            config = config.set_override("http.workers", http_workers)?;
        }

        if let Some(http_affinity) = self.http_affinity.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = http_affinity, "overriding 'http.affinity'");
            config = config.set_override("http.affinity", http_affinity)?;
        }

        if let Some(http_keep_alive) = self.http_keep_alive.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = http_keep_alive, "overriding 'traffic_shaping.router.keep_alive'");
            config = config.set_override("traffic_shaping.router.keep_alive", http_keep_alive)?;
        }

        if let Some(http_shutdown_timeout) = self.http_shutdown_timeout.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = http_shutdown_timeout, "overriding 'http.shutdown_timeout'");
            config = config.set_override("http.shutdown_timeout", http_shutdown_timeout)?;
        }

        if let Some(entity_reuse) = self.traffic_shaping_entity_reuse.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = entity_reuse, "overriding 'traffic_shaping.entity_reuse'");
            config = config.set_override("traffic_shaping.entity_reuse", entity_reuse)?;
        }

        if let Some(plugin_supergraph_runtimes) = self.plugin_supergraph_runtimes.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = plugin_supergraph_runtimes, "overriding 'cache.router.plugin_supergraph_runtimes'");
            config = config.set_override(
                "cache.router.plugin_supergraph_runtimes",
                plugin_supergraph_runtimes,
            )?;
        }

        let configured_supergraph_sources = [
            self.supergraph_file_path.is_some(),
            self.hive_console_cdn_endpoint.is_some(),
            self.apollo_key.is_some(),
        ]
        .into_iter()
        .filter(|configured| *configured)
        .count();
        if configured_supergraph_sources > 1 {
            return Err(EnvVarOverridesError::ConflictingSupergraphSource);
        }

        if let Some(supergraph_file_path) = self.supergraph_file_path.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = supergraph_file_path, "overriding 'supergraph.path'");
            config = config.set_override("supergraph.source", "file")?;
            config = config.set_override("supergraph.path", supergraph_file_path)?;
        }

        if let Some(hive_console_cdn_endpoint) = self.hive_console_cdn_endpoint.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = hive_console_cdn_endpoint, "overriding 'hive_console_cdn_endpoint'");
            config = config.set_override("supergraph.source", "hive")?;

            if hive_console_cdn_endpoint.contains(",") {
                let endpoints: Vec<String> = hive_console_cdn_endpoint
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .collect();
                config = config.set_override("supergraph.endpoint", endpoints)?;
            } else {
                config = config.set_override("supergraph.endpoint", hive_console_cdn_endpoint)?;
            }

            if let Some(hive_console_cdn_key) = self.hive_console_cdn_key.take() {
                debug!(target: CONFIG_LOGGING_TARGET, "overriding 'hive_console_cdn_key'");
                config = config.set_override("supergraph.key", hive_console_cdn_key)?;
            } else {
                return Err(EnvVarOverridesError::MissingRequiredEnvVar("HIVE_CDN_KEY"));
            }

            if let Some(hive_console_cdn_poll_interval) = self.hive_console_cdn_poll_interval.take()
            {
                debug!(target: CONFIG_LOGGING_TARGET, value = hive_console_cdn_poll_interval, "overriding 'hive_console_cdn_poll_interval'");
                config = config
                    .set_override("supergraph.poll_interval", hive_console_cdn_poll_interval)?;
            }
        }

        if let Some(apollo_key) = self.apollo_key.take() {
            debug!(target: CONFIG_LOGGING_TARGET, "overriding 'apollo_key'");
            config = config.set_override("supergraph.source", "apollo_graphos")?;
            config = config.set_override("supergraph.key", apollo_key)?;

            if let Some(apollo_graph_ref) = self.apollo_graph_ref.take() {
                debug!(target: CONFIG_LOGGING_TARGET, value = apollo_graph_ref, "overriding 'apollo_graph_ref'");
                config = config.set_override("supergraph.graph_ref", apollo_graph_ref)?;
            } else {
                return Err(EnvVarOverridesError::MissingRequiredEnvVar(
                    "APOLLO_GRAPH_REF",
                ));
            }

            if let Some(apollo_uplink_endpoints) = self.apollo_uplink_endpoints.take() {
                debug!(target: CONFIG_LOGGING_TARGET, value = apollo_uplink_endpoints, "overriding 'apollo_uplink_endpoints'");
                let endpoints: Vec<String> = apollo_uplink_endpoints
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .collect();
                config = config.set_override("supergraph.endpoint", endpoints)?;
            }
        }

        if let Some(enabled) = self.hive_tracing_enabled.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = enabled, "overriding 'hive_tracing_enabled'");
            config = config.set_override("telemetry.hive.tracing.enabled", enabled)?;
        }

        if let Some(enabled) = self.hive_usage_reporting_enabled.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = enabled, "overriding 'hive_usage_reporting_enabled'");
            config = config.set_override("telemetry.hive.usage_reporting.enabled", enabled)?;
        }

        if let Some(hive_access_token) = self.hive_access_token.take() {
            debug!(target: CONFIG_LOGGING_TARGET, "overriding 'hive_access_token'");
            config = config.set_override("telemetry.hive.token", hive_access_token)?;
        }

        if let Some(hive_target) = self.hive_target.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = hive_target, "overriding 'hive_target'");
            config = config.set_override("telemetry.hive.target", hive_target)?;
        }

        if let Some(tracing_sampling_rate) = self.tracing_sampling_rate.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = tracing_sampling_rate, "overriding 'tracing_sampling_rate'");

            config =
                config.set_override("telemetry.tracing.collect.sampling", tracing_sampling_rate)?;
        }

        // Laboratory overrides
        if let Some(laboratory_enabled) = self.laboratory_enabled.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = laboratory_enabled, "overriding 'laboratory_enabled'");
            config = config.set_override("laboratory.enabled", laboratory_enabled)?;
        }

        if let Some(websocket_enabled) = self.websocket_enabled.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = websocket_enabled, "overriding 'websocket_enabled'");
            config = config.set_override("websocket.enabled", websocket_enabled)?;
        }

        if let Some(subscriptions_enabled) = self.subscriptions_enabled.take() {
            debug!(target: CONFIG_LOGGING_TARGET, value = subscriptions_enabled, "overriding 'subscriptions_enabled'");
            config = config.set_override("subscriptions.enabled", subscriptions_enabled)?;
        }

        if let Some(experimental_abstract_type_folding) =
            self.query_planner_experimental_abstract_type_folding.take()
        {
            debug!(target: CONFIG_LOGGING_TARGET, value = experimental_abstract_type_folding, "overriding 'experimental_abstract_type_folding'");
            config = config.set_override(
                "query_planner.experimental_abstract_type_folding",
                experimental_abstract_type_folding,
            )?;
        }

        if let Some(disable_subgraph_error_masking) = self.disable_subgraph_error_masking.take() {
            debug!(
                "[config-override] 'disable_subgraph_error_masking' = {}",
                disable_subgraph_error_masking
            );

            config =
                config.set_override("error_masking.enabled", !disable_subgraph_error_masking)?;
        }

        if let Some(value) = self.disable_int_value_range_validation.take() {
            let disabled = matches!(value.as_str(), "true" | "1");
            debug!(target: CONFIG_LOGGING_TARGET, value = disabled, "overriding 'validation.disable_int_value_range_validation'");
            config =
                config.set_override("validation.disable_int_value_range_validation", disabled)?;
        }

        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use config_rs::{Config, File, FileFormat};

    use crate::config::{
        http_server::{HttpAffinityConfig, HttpWorkersConfig},
        HiveRouterConfig,
    };

    use super::*;

    fn config_from_overrides(overrides: EnvVarOverrides) -> HiveRouterConfig {
        overrides
            .apply_overrides(Config::builder())
            .unwrap()
            .build()
            .unwrap()
            .try_deserialize::<HiveRouterConfig>()
            .unwrap()
    }

    fn hive_documents(overrides: HivePersistedDocumentsOverrides) -> serde_json::Value {
        let mut config: PersistedDocumentsConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "storage": { "type": "hive", "endpoint": "https://its-own.example.com", "key": "its-own-key" },
        }))
        .unwrap();
        overrides.apply(&mut config);
        let storage = serde_json::to_value(&config.storage).unwrap();
        serde_json::json!([storage["endpoint"], storage["key"]])
    }

    #[test]
    fn hive_persisted_documents_take_the_cdn_variables() {
        // a list of endpoints, as `HIVE_CDN_ENDPOINT` takes for the supergraph
        assert_eq!(
            hive_documents(HivePersistedDocumentsOverrides {
                endpoint: Some(" https://a.example.com , https://b.example.com,".to_string()),
                key: Some("a-key".to_string()),
            }),
            serde_json::json!([["https://a.example.com", "https://b.example.com"], "a-key"])
        );
        // each of the two on its own
        assert_eq!(
            hive_documents(HivePersistedDocumentsOverrides {
                endpoint: Some("https://a.example.com".to_string()),
                key: None,
            }),
            serde_json::json!(["https://a.example.com", "its-own-key"])
        );
        // set, but holding nothing
        assert_eq!(
            hive_documents(HivePersistedDocumentsOverrides {
                endpoint: Some(" , ".to_string()),
                key: Some("  ".to_string()),
            }),
            serde_json::json!(["https://its-own.example.com", "its-own-key"])
        );
    }

    #[test]
    fn tracing_sampling_rate_override_sets_tracing_collect_sampling() {
        let config = config_from_overrides(EnvVarOverrides {
            tracing_sampling_rate: Some(0.25),
            ..Default::default()
        });

        assert_eq!(config.telemetry.tracing.collect.sampling, 0.25);
    }

    #[test]
    fn tracing_sampling_rate_override_wins_over_config_file_value() {
        let config = EnvVarOverrides {
            tracing_sampling_rate: Some(0.1),
            ..Default::default()
        }
        .apply_overrides(Config::builder().add_source(File::from_str(
            r#"
telemetry:
  tracing:
    collect:
      sampling: 0.75
"#,
            FileFormat::Yaml,
        )))
        .unwrap()
        .build()
        .unwrap()
        .try_deserialize::<HiveRouterConfig>()
        .unwrap();

        assert_eq!(config.telemetry.tracing.collect.sampling, 0.1);
    }

    #[test]
    fn http_keep_alive_override_sets_http_keep_alive() {
        let config = config_from_overrides(EnvVarOverrides {
            http_keep_alive: Some("80s".to_string()),
            ..Default::default()
        });

        assert_eq!(
            config.traffic_shaping.router.keep_alive,
            std::time::Duration::from_secs(80)
        );
    }

    #[test]
    fn http_keep_alive_override_wins_over_config_file_value() {
        let config = EnvVarOverrides {
            http_keep_alive: Some("80s".to_string()),
            ..Default::default()
        }
        .apply_overrides(Config::builder().add_source(File::from_str(
            r#"
traffic_shaping:
  router:
    keep_alive: 5s
"#,
            FileFormat::Yaml,
        )))
        .unwrap()
        .build()
        .unwrap()
        .try_deserialize::<HiveRouterConfig>()
        .unwrap();

        assert_eq!(
            config.traffic_shaping.router.keep_alive,
            std::time::Duration::from_secs(80)
        );
    }

    #[test]
    fn http_shutdown_timeout_override_sets_http_shutdown_timeout() {
        let config = config_from_overrides(EnvVarOverrides {
            http_shutdown_timeout: Some("90s".to_string()),
            ..Default::default()
        });

        assert_eq!(
            config.http.shutdown_timeout,
            std::time::Duration::from_secs(90)
        );
    }

    #[test]
    fn http_shutdown_timeout_override_wins_over_config_file_value() {
        let config = EnvVarOverrides {
            http_shutdown_timeout: Some("90s".to_string()),
            ..Default::default()
        }
        .apply_overrides(Config::builder().add_source(File::from_str(
            r#"
http:
  shutdown_timeout: 45s
"#,
            FileFormat::Yaml,
        )))
        .unwrap()
        .build()
        .unwrap()
        .try_deserialize::<HiveRouterConfig>()
        .unwrap();

        assert_eq!(
            config.http.shutdown_timeout,
            std::time::Duration::from_secs(90)
        );
    }

    fn config_from_yaml_and_overrides(
        yaml: &str,
        overrides: EnvVarOverrides,
    ) -> Result<HiveRouterConfig, ConfigError> {
        overrides
            .apply_overrides(Config::builder().add_source(File::from_str(yaml, FileFormat::Yaml)))
            .unwrap()
            .build()?
            .try_deserialize::<HiveRouterConfig>()
    }

    #[test]
    fn http_workers_override_accepts_modes_and_counts() {
        for (value, expected) in [
            ("cpuset", HttpWorkersConfig::Cpuset),
            ("container", HttpWorkersConfig::Container),
            ("4", HttpWorkersConfig::Count(NonZeroUsize::new(4).unwrap())),
        ] {
            let config = config_from_overrides(EnvVarOverrides {
                http_workers: Some(value.to_string()),
                ..Default::default()
            });

            assert_eq!(config.http.workers, expected, "ROUTER_HTTP_WORKERS={value}");
        }
    }

    #[test]
    fn http_workers_override_wins_over_config_file_value() {
        let config = config_from_yaml_and_overrides(
            "http:\n  workers: 2\n",
            EnvVarOverrides {
                http_workers: Some("container".to_string()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(config.http.workers, HttpWorkersConfig::Container);
    }

    #[test]
    fn http_workers_from_config_file() {
        for (yaml, expected) in [
            (
                "http:\n  workers: 2\n",
                HttpWorkersConfig::Count(NonZeroUsize::new(2).unwrap()),
            ),
            (
                "http:\n  workers: \"2\"\n",
                HttpWorkersConfig::Count(NonZeroUsize::new(2).unwrap()),
            ),
            (
                "http:\n  workers: container\n",
                HttpWorkersConfig::Container,
            ),
            ("http:\n  workers: ~\n", HttpWorkersConfig::Cpuset),
            ("http: {}\n", HttpWorkersConfig::Cpuset),
        ] {
            let config = config_from_yaml_and_overrides(yaml, EnvVarOverrides::default())
                .unwrap_or_else(|err| panic!("{yaml:?} should deserialize: {err}"));

            assert_eq!(config.http.workers, expected, "{yaml:?}");
        }
    }

    #[test]
    fn http_workers_rejects_zero() {
        let override_err = config_from_yaml_and_overrides(
            "",
            EnvVarOverrides {
                http_workers: Some("0".to_string()),
                ..Default::default()
            },
        )
        .expect_err("ROUTER_HTTP_WORKERS=0 should be rejected");
        let file_err =
            config_from_yaml_and_overrides("http:\n  workers: 0\n", EnvVarOverrides::default())
                .expect_err("workers: 0 should be rejected");

        for err in [override_err, file_err] {
            assert!(
                err.to_string()
                    .contains(r#"expected a positive integer, "cpuset" or "container""#),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn http_affinity_from_config_file() {
        for (yaml, expected) in [
            ("http: {}\n", HttpAffinityConfig::Disabled),
            (
                "http:\n  affinity: disabled\n",
                HttpAffinityConfig::Disabled,
            ),
            ("http:\n  affinity: cpu\n", HttpAffinityConfig::Cpu),
        ] {
            let config = config_from_yaml_and_overrides(yaml, EnvVarOverrides::default())
                .unwrap_or_else(|err| panic!("{yaml:?} should deserialize: {err}"));

            assert_eq!(config.http.affinity, expected, "{yaml:?}");
        }
    }

    #[test]
    fn http_affinity_override_wins_over_config_file_value() {
        for (file, value, expected) in [
            ("disabled", "cpu", HttpAffinityConfig::Cpu),
            ("cpu", "disabled", HttpAffinityConfig::Disabled),
        ] {
            let config = config_from_yaml_and_overrides(
                &format!("http:\n  affinity: {file}\n"),
                EnvVarOverrides {
                    http_affinity: Some(value.to_string()),
                    ..Default::default()
                },
            )
            .unwrap();

            assert_eq!(
                config.http.affinity, expected,
                "ROUTER_HTTP_AFFINITY={value}"
            );
        }
    }

    #[test]
    fn http_affinity_rejects_unknown_values() {
        let override_err = config_from_yaml_and_overrides(
            "",
            EnvVarOverrides {
                http_affinity: Some("core".to_string()),
                ..Default::default()
            },
        )
        .expect_err("ROUTER_HTTP_AFFINITY=core should be rejected");
        let file_err =
            config_from_yaml_and_overrides("http:\n  affinity: core\n", EnvVarOverrides::default())
                .expect_err("affinity: core should be rejected");

        for err in [override_err, file_err] {
            assert!(err.to_string().contains("core"), "unexpected error: {err}");
        }
    }

    #[test]
    fn disable_int_value_range_validation_override_accepts_true_and_1() {
        for value in ["true", "1"] {
            let config = config_from_overrides(EnvVarOverrides {
                disable_int_value_range_validation: Some(value.to_string()),
                ..Default::default()
            });
            assert!(
                config.validation.disable_int_value_range_validation,
                "{value}"
            );
        }
    }

    #[test]
    fn disable_int_value_range_validation_override_wins_over_config_file_value() {
        let config = config_from_yaml_and_overrides(
            "validation:\n  disable_int_value_range_validation: true\n",
            EnvVarOverrides {
                disable_int_value_range_validation: Some("false".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!config.validation.disable_int_value_range_validation);
    }

    #[test]
    fn query_planner_experimental_abstract_type_folding_override_sets_config() {
        let config = config_from_overrides(EnvVarOverrides {
            query_planner_experimental_abstract_type_folding: Some(true),
            ..Default::default()
        });

        assert!(config.query_planner.experimental_abstract_type_folding);
    }

    #[test]
    fn query_planner_experimental_abstract_type_folding_override_wins_over_config_file_value() {
        let config = EnvVarOverrides {
            query_planner_experimental_abstract_type_folding: Some(true),
            ..Default::default()
        }
        .apply_overrides(Config::builder().add_source(File::from_str(
            r#"
query_planner:
  experimental_abstract_type_folding: false
"#,
            FileFormat::Yaml,
        )))
        .unwrap()
        .build()
        .unwrap()
        .try_deserialize::<HiveRouterConfig>()
        .unwrap();

        assert!(config.query_planner.experimental_abstract_type_folding);
    }

    #[test]
    fn plugin_supergraph_runtimes_override_accepts_zero_and_wins_over_config_file() {
        let config = EnvVarOverrides {
            plugin_supergraph_runtimes: Some(0),
            ..Default::default()
        }
        .apply_overrides(Config::builder().add_source(File::from_str(
            "cache:\n  router:\n    plugin_supergraph_runtimes: 20\n",
            FileFormat::Yaml,
        )))
        .unwrap()
        .build()
        .unwrap()
        .try_deserialize::<HiveRouterConfig>()
        .unwrap();

        assert_eq!(config.cache.router.plugin_supergraph_runtimes, 0);
    }
}
