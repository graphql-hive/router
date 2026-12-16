use std::collections::{HashMap, HashSet};

use crate::config::error_masking::{ErrorMaskingConfig, ExtensionsMaskingConfig};
use crate::executor::response::graphql_error::{GraphQLError, GraphQLErrorExtensions};

pub struct ErrorMaskingRuntime {
    redacted_error_message: String,

    // Error masking for the error message, split by "all" and subgraph-specific
    default_error_masking: bool,
    per_subgraph_error_masking: HashMap<String, bool>,

    // Error masking for the error extensions, split by "all" and subgraph-specific
    default_extensions_masking: Option<RedactExtensionsPlan>,
    per_subgraph_extensions_masking: HashMap<String, Option<RedactExtensionsPlan>>,
}

impl ErrorMaskingRuntime {
    pub fn apply(&self, err: &mut GraphQLError) {
        if let Some(service_name) = &err.extensions.service_name {
            let should_mask_message = self
                .per_subgraph_error_masking
                .get(service_name)
                .copied()
                .unwrap_or(self.default_error_masking);

            if should_mask_message {
                err.message.clone_from(&self.redacted_error_message);
            }

            let extensions_masking_config = self
                .per_subgraph_extensions_masking
                .get(service_name)
                .and_then(|plan| plan.as_ref())
                .or(self.default_extensions_masking.as_ref());

            if let Some(plan) = extensions_masking_config {
                plan.apply(&mut err.extensions);
            }
        }
    }

    pub fn compile_from_config(config: &ErrorMaskingConfig) -> Option<Self> {
        if !config.enabled {
            return None;
        }

        Some(Self {
            redacted_error_message: config.redacted_error_message.clone(),
            default_error_masking: config.all.enabled,
            per_subgraph_error_masking: config
                .subgraphs
                .as_ref()
                .map(|subgraphs| {
                    subgraphs
                        .iter()
                        .map(|(name, cfg)| {
                            (name.clone(), cfg.enabled.unwrap_or(config.all.enabled))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            default_extensions_masking: config.all.extensions.as_ref().map(|v| v.into()),
            per_subgraph_extensions_masking: config
                .subgraphs
                .as_ref()
                .map(|subgraphs| {
                    subgraphs
                        .iter()
                        .map(|(name, cfg)| {
                            (name.clone(), cfg.extensions.as_ref().map(|v| v.into()))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

enum RedactExtensionsPlan {
    Allow(Vec<String>),
    Deny(Vec<String>),
}

impl From<&ExtensionsMaskingConfig> for RedactExtensionsPlan {
    fn from(config: &ExtensionsMaskingConfig) -> Self {
        match config {
            ExtensionsMaskingConfig::AllowList { keys } => Self::Allow(keys.clone()),
            ExtensionsMaskingConfig::DenyList { keys } => Self::Deny(keys.clone()),
        }
    }
}

impl RedactExtensionsPlan {
    pub fn apply(&self, extensions: &mut GraphQLErrorExtensions) {
        match self {
            RedactExtensionsPlan::Allow(list) => {
                Self::apply_allow_list(extensions, list);
            }
            RedactExtensionsPlan::Deny(list) => {
                Self::apply_deny_list(extensions, list);
            }
        }
    }

    fn apply_deny_list(extensions: &mut GraphQLErrorExtensions, list: &[String]) {
        for removal_path in list {
            Self::remove_field(extensions, removal_path);
        }
    }

    fn apply_allow_list(extensions: &mut GraphQLErrorExtensions, list: &[String]) {
        let mut allow_code = false;
        let mut allow_service_name = false;
        let mut allow_affected_path = false;
        let mut allowed_keys = HashSet::new();

        for key in list {
            match key.as_str() {
                "code" => allow_code = true,
                "service" => allow_service_name = true,
                "affectedPath" => allow_affected_path = true,
                _ => {}
            }
            // a `code` or `service` that isn't a string is with the other keys
            allowed_keys.insert(key.as_str());
        }

        if !allow_code {
            extensions.code = None;
        }

        if !allow_service_name {
            extensions.service_name = None;
        }

        if !allow_affected_path {
            extensions.affected_path = None;
        }

        extensions
            .extensions
            .retain(|key, _| allowed_keys.contains(key.as_str()));
    }

    fn remove_field(extensions: &mut GraphQLErrorExtensions, key: &str) {
        match key {
            "code" => {
                extensions.code = None;
            }
            "service" => {
                extensions.service_name = None;
            }
            "affectedPath" => {
                extensions.affected_path = None;
            }
            _ => {}
        }
        // a `code` or `service` that isn't a string is with the other keys
        extensions.extensions.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::RedactExtensionsPlan;
    use crate::executor::response::graphql_error::GraphQLError;

    #[test]
    fn a_non_string_code_and_service_are_masked_like_strings() {
        let masked = |plan: RedactExtensionsPlan| {
            let mut error: GraphQLError = sonic_rs::from_str(
                r#"{"message":"x","extensions":{"code":3002,"service":7,"other":1}}"#,
            )
            .unwrap();
            error = error.add_subgraph_name("users");
            plan.apply(&mut error.extensions);
            sonic_rs::to_string(&error.extensions).unwrap()
        };
        let keys = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        use RedactExtensionsPlan::{Allow, Deny};
        assert_eq!(masked(Allow(keys(&["code"]))), r#"{"code":3002}"#);
        assert_eq!(masked(Allow(keys(&["other"]))), r#"{"other":1}"#);
        assert_eq!(masked(Deny(keys(&["code", "service"]))), r#"{"other":1}"#);
        assert_eq!(
            masked(Deny(keys(&["service"]))),
            r#"{"code":3002,"other":1}"#
        );
    }
}
