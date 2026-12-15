use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AuthorizationConfig {
    pub directives: AuthorizationDirectivesConfig,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AuthorizationDirectivesConfig {
    #[serde(default = "default_directives_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub unauthorized: UnauthorizedConfig,
    /// Skips `@authenticated` and `@requiresScopes` when the `jwt` module is off.
    ///
    /// Off by default: they're enforced without the `jwt` module too. A plugin can
    /// authenticate requests itself (see the authentication API of the request context), and a
    /// request nothing authenticated is anonymous. `@policy` is enforced either way.
    #[serde(default = "default_skip_authentication_rules_without_jwt")]
    pub skip_authentication_rules_without_jwt: bool,
}

#[derive(Default, Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct UnauthorizedConfig {
    #[serde(default)]
    pub mode: UnauthorizedMode,
}

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub enum UnauthorizedMode {
    #[default]
    Filter,
    Reject,
}

fn default_directives_enabled() -> bool {
    true
}

fn default_skip_authentication_rules_without_jwt() -> bool {
    false
}

impl Default for AuthorizationDirectivesConfig {
    fn default() -> Self {
        Self {
            enabled: default_directives_enabled(),
            unauthorized: Default::default(),
            skip_authentication_rules_without_jwt: default_skip_authentication_rules_without_jwt(),
        }
    }
}
