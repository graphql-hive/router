use std::collections::HashMap;

use http::Uri;
use human_size::Size;
use schemars::JsonSchema;
use serde::{de, Deserialize, Deserializer, Serialize};

use super::{
    headers::RequestHeaderRule,
    traffic_shaping::{ClientTLSConfig, DurationOrExpression},
};
use crate::query_planner::connectors::mapping::{has_dot_segments, validate_http_origin};

#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorsConfig {
    /// Maximum HTTP requests per GraphQL execution for each connector source.
    pub max_requests_per_operation_per_source: Option<usize>,
    #[serde(default)]
    pub sources: ConnectorSources<ConnectorSourceConfig>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorSourceConfig {
    /// Replaces the base URL defined on the named source.
    #[serde(default, deserialize_with = "deserialize_override_url")]
    pub override_url: Option<String>,
    /// JSON values accessible as `$config` when evaluating this source's mappings.
    #[serde(
        default,
        rename = "$config",
        deserialize_with = "deserialize_mapping_config"
    )]
    pub mapping_config: serde_json::Map<String, serde_json::Value>,
    /// Overrides the default request budget for this source.
    pub max_requests_per_operation: Option<usize>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorLimitsConfig {
    #[serde(default)]
    pub all: ConnectorResponseLimits,
    #[serde(default)]
    pub sources: ConnectorSources<ConnectorResponseLimits>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorResponseLimits {
    /// Maximum encoded and decoded HTTP response body size, such as `1MiB`.
    #[schemars(with = "Option<String>")]
    pub http_max_response_size: Option<Size>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorTrafficShapingConfig {
    #[serde(default)]
    pub sources: ConnectorSources<ConnectorSourceTrafficShaping>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorSourceTrafficShaping {
    /// Timeout for one connector HTTP request. Defaults to `traffic_shaping.all.request_timeout`.
    pub request_timeout: Option<DurationOrExpression>,
    /// TLS policy for this source. GraphQL subgraph TLS settings do not apply.
    pub tls: Option<ClientTLSConfig>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorHeadersConfig {
    #[serde(default)]
    pub all: ConnectorHeaderRules,
    #[serde(default)]
    pub sources: ConnectorSources<ConnectorHeaderRules>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorHeaderRules {
    #[serde(default)]
    pub request: Vec<RequestHeaderRule>,
}

/// Settings keyed by a single, case-sensitive `subgraph.source` string.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(transparent, bound(deserialize = "T: Deserialize<'de>"))]
#[schemars(transparent)]
pub struct ConnectorSources<T>(
    #[serde(deserialize_with = "deserialize_source_map")]
    #[schemars(extend("propertyNames" = {"pattern": r"^[^\s\x00-\x1f\x7f]+\.[a-zA-Z][a-zA-Z0-9_-]{0,63}$"}))]
    pub HashMap<String, T>,
);

impl<T> Default for ConnectorSources<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

fn deserialize_source_map<'de, D, T>(deserializer: D) -> Result<HashMap<String, T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let sources = HashMap::<String, T>::deserialize(deserializer)?;
    for key in sources.keys() {
        let valid = key.rsplit_once('.').is_some_and(|(subgraph, source)| {
            !subgraph.is_empty()
                && !subgraph
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace())
                && source
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphabetic)
                && source.len() <= 64
                && source
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        });
        if !valid {
            return Err(de::Error::custom(
                "expected a connector source key in subgraph.source form",
            ));
        }
    }
    Ok(sources)
}

fn deserialize_override_url<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(deserializer)?;
    if let Some(value) = &value {
        if parse_override_url(value).is_none() {
            return Err(de::Error::custom("expected a literal absolute HTTP(S) connector URL without userinfo, fragment, or dot segments"));
        }
    }
    Ok(value)
}

pub(crate) fn parse_override_url(value: &str) -> Option<Uri> {
    let uri = value.parse::<Uri>().ok()?;
    (!value.contains(['#', '{', '}', '\\'])
        && validate_http_origin(&uri).is_ok()
        && uri
            .authority()
            .is_some_and(|authority| !authority.as_str().contains('@'))
        && !has_dot_segments(uri.path())
        && url::Url::parse(value).is_ok())
    .then_some(uri)
}

fn deserialize_mapping_config<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<serde_json::Map<String, serde_json::Value>, D::Error> {
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(de::Error::custom(
            "expected a JSON object for connector $config",
        )),
    }
}
