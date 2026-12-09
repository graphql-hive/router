use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::primitives::{file_path::FilePath, single_or_multiple::SingleOrMultiple};

/// Model Context Protocol (MCP) server, so AI agents can call the graph.
///
/// Every named query and mutation from `operations` becomes an MCP tool. A tool call runs
/// through the regular GraphQL pipeline (JWT, authorization, demand control, plugins,
/// usage reporting), MCP adds no security model of its own.
///
/// Tool data lives in GraphQL descriptions: the operation's description is the tool's
/// description, a variable's description describes the input. Both can start with a YAML
/// front matter block (`---` ... `---`) for metadata like `name`, `annotations` or `inject`.
///
/// ```yaml
/// mcp:
///   enabled: true
///   operations:
///     - directory: ./mcp-operations
/// ```
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct McpConfig {
    /// Enables the MCP endpoint. Disabled by default.
    #[serde(default)]
    pub enabled: bool,
    /// The HTTP path of the MCP endpoint. Served on the same port as GraphQL.
    #[serde(default = "default_path")]
    pub path: String,
    /// Where tool operations come from. Each named query and mutation found is a tool.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operations: Vec<McpOperationsSource>,
    /// How often the operation sources are checked for changes.
    #[serde(
        default = "default_poll_interval",
        with = "humantime_serde",
        skip_serializing_if = "is_default_poll_interval"
    )]
    #[schemars(with = "String")]
    pub poll_interval: Duration,
    /// Free text sent to agents in the `initialize` response, a place for "how to use this server".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Tools to explore the schema and run any operation. Off by default, they expose the whole
    /// API to the agent.
    #[serde(default)]
    pub explore: McpExploreConfig,
    /// OAuth discovery for MCP clients. Tokens themselves are validated by the `jwt` config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<McpAuthConfig>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum McpOperationsSource {
    /// A directory of `.graphql` / `.gql` files, read recursively. A broken operation is
    /// skipped (and logged), the rest keep working.
    Directory(FilePath),
    /// A persisted documents manifest file (key-value JSON or the `apollo-persisted-query-manifest`
    /// format). It's a release, so it's all or nothing: one broken operation rejects the new
    /// manifest and the last good one keeps serving.
    Manifest(FilePath),
    /// An app deployment from Hive Console, read from the CDN. All or nothing like `manifest`.
    /// A retired version serves no tools.
    Hive(McpHiveSource),
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
pub struct McpHiveSource {
    /// The app deployment's name.
    pub app: String,
    /// The app deployment's version.
    pub version: String,
    /// The CDN endpoint of the Hive Console target. Can also be set using the `HIVE_CDN_ENDPOINT`
    /// environment variable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<SingleOrMultiple<String>>,
    /// The CDN access token. Can also be set using the `HIVE_CDN_KEY` environment variable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct McpExploreConfig {
    /// Adds the `search`, `introspect` and `validate` tools.
    #[serde(default)]
    pub enabled: bool,
    /// Adds the `execute` tool, which runs any operation the agent writes.
    #[serde(default)]
    pub execute: McpExecuteMode,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum McpExecuteMode {
    /// No `execute` tool.
    #[default]
    Off,
    /// `execute` runs queries only.
    Queries,
    /// `execute` runs queries and mutations.
    All,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
pub struct McpAuthConfig {
    /// The MCP server's own URL, its OAuth resource identifier. Tokens should be issued for it,
    /// so add it to `jwt.audiences` too.
    pub resource: String,
    /// The OAuth authorization servers MCP clients log in with.
    pub authorization_servers: Vec<String>,
    /// Scopes clients can ask for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes_supported: Vec<String>,
}

fn default_path() -> String {
    "/mcp".to_string()
}

fn default_poll_interval() -> Duration {
    Duration::from_secs(10)
}

fn is_default_poll_interval(value: &Duration) -> bool {
    *value == default_poll_interval()
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: default_path(),
            operations: Vec::new(),
            poll_interval: default_poll_interval(),
            instructions: None,
            explore: McpExploreConfig::default(),
            auth: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use config_rs::{Config, ConfigError, File, FileFormat};

    use super::*;

    fn parse(yaml: &str) -> Result<McpConfig, ConfigError> {
        Config::builder()
            .add_source(File::from_str(yaml, FileFormat::Yaml))
            .build()?
            .try_deserialize::<McpConfig>()
    }

    #[test]
    fn defaults() {
        let config = parse("enabled: true").unwrap();
        assert!(config.enabled);
        assert_eq!(config.path, "/mcp");
        assert_eq!(config.poll_interval, Duration::from_secs(10));
        assert!(!config.explore.enabled);
        assert_eq!(config.explore.execute, McpExecuteMode::Off);
    }

    #[test]
    fn parses_sources_and_explore() {
        let parse = |yaml| {
            crate::config::primitives::file_path::with_start_path(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
                || parse(yaml),
            )
        };
        let config = parse(
            r#"
operations:
  - directory: ./src
  - manifest: ./Cargo.toml
  - hive:
      app: web
      version: 1.2.0
poll_interval: 2s
explore:
  enabled: true
  execute: queries
auth:
  resource: https://api.example.com/mcp
  authorization_servers: [https://auth.example.com]
"#,
        )
        .unwrap();
        assert!(matches!(
            config.operations[0],
            McpOperationsSource::Directory(_)
        ));
        assert!(matches!(
            config.operations[1],
            McpOperationsSource::Manifest(_)
        ));
        let McpOperationsSource::Hive(hive) = &config.operations[2] else {
            panic!("expected a hive source");
        };
        assert_eq!((hive.app.as_str(), hive.version.as_str()), ("web", "1.2.0"));
        assert_eq!(config.poll_interval, Duration::from_secs(2));
        assert_eq!(config.explore.execute, McpExecuteMode::Queries);
        assert_eq!(config.auth.unwrap().resource, "https://api.example.com/mcp");
    }
}
