use std::{collections::HashMap, fmt};

use http::Uri;
use human_size::Size;
use schemars::JsonSchema;
use serde::{de, Deserialize, Deserializer, Serialize};

use super::{
    headers::RequestHeaderRule,
    traffic_shaping::{ClientTLSConfig, DurationOrExpression},
};
use crate::query_planner::connectors::mapping::{has_dot_segments, validate_http_origin};

/// Request budgets and source settings for Apollo Connectors.
#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(example = serde_json::json!({
    "max_requests_per_operation_per_source": 100,
    "sources": { "catalog.rest": {
        "override_url": "https://catalog.example.com/v2",
        "$config": { "locale": "en-US" },
        "max_requests_per_operation": 25
    } }
}))]
#[non_exhaustive]
pub struct ConnectorsConfig {
    /// Maximum number of HTTP requests per GraphQL execution, counted separately for each source
    /// and for each connector that does not use a source. By default, requests are not capped.
    /// A value of `0` blocks HTTP requests, and a per-source budget overrides this default.
    pub max_requests_per_operation_per_source: Option<usize>,
    /// Overrides for named sources, keyed by `"<subgraph>.<source>"`. Empty by default.
    #[serde(default)]
    pub sources: ConnectorSources<ConnectorSourceConfig>,
}

/// Overrides for one named Apollo Connector source.
#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorSourceConfig {
    /// Replaces the source's base URL. The default is the URL declared in the supergraph.
    /// The override must be a literal absolute HTTP or HTTPS URL without user info, a fragment,
    /// or dot segments.
    #[serde(
        default,
        serialize_with = "http_serde::option::uri::serialize",
        deserialize_with = "deserialize_override_url"
    )]
    #[schemars(with = "Option<String>")]
    pub override_url: Option<Uri>,
    /// A JSON object exposed as `$config` when evaluating this source's mappings.
    /// Defaults to an empty object. Nested values may be any JSON type.
    #[serde(
        default,
        rename = "$config",
        deserialize_with = "deserialize_mapping_config"
    )]
    pub mapping_config: serde_json::Map<String, serde_json::Value>,
    /// Maximum number of HTTP requests from this source per GraphQL execution.
    /// Defaults to `connectors.max_requests_per_operation_per_source`. A value of `0` blocks HTTP
    /// requests from this source.
    pub max_requests_per_operation: Option<usize>,
    /// Signs requests to this source with AWS Signature Version 4.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aws_sig_v4: Option<AwsSigV4Config>,
}

/// Settings for signing requests to one connector source, keyed by `subgraph.source`.
/// The source must have a static HTTP(S) origin in its base URL or `override_url`.
/// Use HTTPS outside local development to protect signed requests and session tokens.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AwsSigV4Config {
    /// AWS region used to scope the signature, for example `us-east-1`.
    #[serde(deserialize_with = "deserialize_signing_scope")]
    pub region: String,
    /// AWS signing service name, for example `dynamodb`, `lambda`, or `execute-api`.
    #[serde(deserialize_with = "deserialize_signing_scope")]
    pub service_name: String,
    /// Credential source used to sign requests.
    pub credentials: AwsSigV4Credentials,
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum AwsSigV4Credentials {
    /// Fixed credentials loaded with the router configuration. Use `from_env` to supply secrets.
    Static {
        /// Non-empty access key ID.
        access_key_id: String,
        /// AWS secret access key.
        secret_access_key: String,
        /// AWS session token for temporary credentials.
        session_token: Option<String>,
    },
    /// AWS SDK default credential chain: environment variables, shared profiles, web identity, ECS, and EC2 metadata. IAM Identity Center profiles are not supported.
    DefaultChain {},
}

impl fmt::Debug for AwsSigV4Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Static { .. } => "Static([redacted])",
            Self::DefaultChain {} => "DefaultChain",
        })
    }
}

fn deserialize_signing_scope<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    if value.is_empty()
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(de::Error::custom("expected a non-empty AWS signing scope component containing only ASCII letters, digits, or hyphens"));
    }
    Ok(value)
}

/// HTTP response body limits for Apollo Connectors.
#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(example = serde_json::json!({
    "all": { "http_max_response_size": "1MiB" },
    "sources": { "catalog.rest": { "http_max_response_size": "256KiB" } }
}))]
#[non_exhaustive]
pub struct ConnectorLimitsConfig {
    /// Default limits for all connector HTTP responses, including connectors without a named
    /// source. No size limit is set by default.
    #[serde(default)]
    pub all: ConnectorResponseLimits,
    /// Overrides keyed by `"<subgraph>.<source>"`. An omitted or `null` limit inherits `all`.
    /// The map is empty by default.
    #[serde(default)]
    pub sources: ConnectorSources<ConnectorResponseLimits>,
}

/// Size limits for the body of each connector HTTP response.
#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorResponseLimits {
    /// Maximum body size both before and after decompression. Use a size with a unit, such as
    /// `512B` or `1MiB`. The response body is uncapped unless a limit is set here or in `all`.
    /// A limit of `0B` permits only empty bodies.
    #[schemars(with = "Option<String>")]
    pub http_max_response_size: Option<Size>,
}

/// HTTP timeouts and TLS settings for named Apollo Connector sources.
#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(example = serde_json::json!({
    "sources": { "catalog.rest": { "request_timeout": "500ms" } }
}))]
#[non_exhaustive]
pub struct ConnectorTrafficShapingConfig {
    /// Settings keyed by `"<subgraph>.<source>"`. Empty by default. Sources without an entry
    /// use `traffic_shaping.all.request_timeout` and the default connector TLS settings.
    #[serde(default)]
    pub sources: ConnectorSources<ConnectorSourceTrafficShaping>,
}

/// HTTP transport settings for one named Apollo Connector source.
#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorSourceTrafficShaping {
    /// Timeout for one HTTP request. Use a duration such as `500ms` or `5s`, or a VRL expression
    /// that returns a duration string or an integer in milliseconds. Defaults to
    /// `traffic_shaping.all.request_timeout`, which is `30s` unless configured otherwise.
    pub request_timeout: Option<DurationOrExpression>,
    /// TLS policy for HTTPS requests from this source. By default, the router verifies server
    /// certificates with its standard trust roots and does not use a client certificate.
    /// GraphQL subgraph TLS settings do not apply. Client authentication requires a static HTTPS
    /// origin.
    pub tls: Option<ClientTLSConfig>,
}

/// Request header rules for Apollo Connectors. GraphQL subgraph rules do not apply.
#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(example = serde_json::json!({
    "all": { "request": [{ "insert": { "name": "x-client-id", "value": "router" } }] },
    "sources": { "catalog.rest": {
        "request": [{ "propagate": { "named": "x-tenant-id", "rename": "x-client-id" } }]
    } }
}))]
#[non_exhaustive]
pub struct ConnectorHeadersConfig {
    /// Rules applied first to all connector HTTP requests, including those without a named source.
    /// No rules are configured by default.
    #[serde(default)]
    pub all: ConnectorHeaderRules,
    /// Rules keyed by `"<subgraph>.<source>"`. These run after `all`, so they can override headers
    /// set there. Empty by default.
    #[serde(default)]
    pub sources: ConnectorSources<ConnectorHeaderRules>,
}

/// Rules for outgoing connector HTTP request headers. Connector response headers are not
/// propagated to clients, and response bodies are uncapped unless `http_max_response_size` is set
/// under `limits.connector`.
///
/// Unlike GraphQL subgraph rules, a connector `propagate` rule replaces existing values for the
/// destination header when it matches, including values inserted by `headers.connector.all`.
/// A connector rule can rename several matched headers to the same destination, preserving all
/// their values. If nothing matches and no default is set, the existing values are left alone.
#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConnectorHeaderRules {
    /// Rules applied in the listed order after the headers declared in the supergraph.
    /// Defaults to an empty list. Only outgoing requests are affected.
    #[serde(default)]
    pub request: Vec<RequestHeaderRule>,
}

/// Settings keyed by a case-sensitive `"<subgraph>.<source>"` string.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(transparent, bound(deserialize = "T: Deserialize<'de>"))]
#[schemars(transparent)]
pub struct ConnectorSources<T>(
    #[serde(deserialize_with = "deserialize_source_map")]
    #[schemars(extend("propertyNames" = {"pattern": r"^[^\s\x00-\x1f\x7f]+\.[a-zA-Z][a-zA-Z0-9_-]{0,63}$"}))]
    /// The entries for individual connector sources. Defaults to an empty map.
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
            return Err(de::Error::custom(format_args!(
                "invalid connector source key {key:?}: expected <subgraph>.<source>"
            )));
        }
    }
    Ok(sources)
}

fn deserialize_override_url<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Uri>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|value| {
            parse_override_url(&value).ok_or_else(|| de::Error::custom("expected a literal absolute HTTP(S) connector URL without userinfo, fragment, or dot segments"))
        })
        .transpose()
}

fn parse_override_url(value: &str) -> Option<Uri> {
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
