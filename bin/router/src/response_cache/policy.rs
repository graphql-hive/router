use std::{collections::HashMap, time::Duration};

use http::HeaderName;

use crate::{
    config::response_cache::{
        MissingMaxAge, MissingScope, ResponseCacheSubgraphsConfig, ScopeConfig, SubgraphCacheConfig,
    },
    vrl::expressions::{CompileExpression, VrlProgram},
};

use super::{key::part, ResponseCacheError};

/// The key headers without `key_headers` in the config. `Authorization`, `Proxy-Authorization`
/// and `Cookie` aren't needed: they make a response private, unless it's explicitly shareable.
const DEFAULT_KEY_HEADERS: [HeaderName; 1] = [http::header::ACCEPT_LANGUAGE];

/// The config resolved for each subgraph, so a fetch never merges `all` with an override.
/// Built once from config, so supergraph reloads don't touch it.
pub struct SubgraphPolicies {
    all: SubgraphPolicy,
    by_subgraph: HashMap<String, SubgraphPolicy>,
}

pub struct SubgraphPolicy {
    pub enabled: bool,
    pub fallback_ttl: Option<Duration>,
    pub scope: PolicyScope,
    /// Lowercased, in config order.
    pub key_headers: Vec<HeaderName>,
    /// The invalidation indexes writes update: none when the endpoint is off, and no scope
    /// index without a scope.
    pub indexes: IndexSet,
    pub missing_max_age: MissingMaxAge,
    pub missing_scope: MissingScope,
    /// Part of every key: a digest of the settings that decide who an entry is shared with and
    /// how it can be purged, so changing one starts from an empty cache.
    pub fingerprint: [u8; 32],
}

/// The invalidation indexes a subgraph's writes update. All on unless turned off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexSet {
    pub subgraph: bool,
    pub type_: bool,
    pub cache_tag: bool,
    pub entity: bool,
    pub scope: bool,
}

impl IndexSet {
    pub const NONE: Self = Self {
        subgraph: false,
        type_: false,
        cache_tag: false,
        entity: false,
        scope: false,
    };

    /// Whether writes update the index of `tag`.
    pub fn covers(&self, tag: &super::tags::Tag) -> bool {
        use super::tags::Tag;
        match tag {
            Tag::Subgraph(_) => self.subgraph,
            Tag::Type { .. } => self.type_,
            Tag::CacheTag { .. } => self.cache_tag,
            Tag::Entity(_) => self.entity,
            Tag::Scope(_) => self.scope,
        }
    }
}

pub enum PolicyScope {
    None,
    /// The scope from `all`. Evaluated at most once per request.
    All,
    /// The subgraph's own scope. Evaluated at most once per request.
    Own(Box<VrlProgram>),
}

impl SubgraphPolicies {
    /// Returns the policies and the compiled `all` scope.
    pub fn from_config(
        config: &ResponseCacheSubgraphsConfig,
        invalidation: bool,
    ) -> Result<(Self, Option<Box<VrlProgram>>), ResponseCacheError> {
        let all_scope = compile_scope("all", &config.all)?;
        let all = resolve(&config.all, None, all_scope.is_some(), None, invalidation)?;
        let by_subgraph = config
            .subgraphs
            .iter()
            .map(|(name, overrides)| {
                let own_scope = compile_scope(name, overrides)?;
                let policy = resolve(
                    &config.all,
                    Some(overrides),
                    all_scope.is_some(),
                    own_scope,
                    invalidation,
                )?;
                Ok((name.clone(), policy))
            })
            .collect::<Result<_, ResponseCacheError>>()?;
        Ok((Self { all, by_subgraph }, all_scope))
    }

    /// The override if there is one, otherwise `all`.
    pub fn get(&self, subgraph_name: &str) -> &SubgraphPolicy {
        self.by_subgraph.get(subgraph_name).unwrap_or(&self.all)
    }
}

fn compile_scope(
    subgraph: &str,
    config: &SubgraphCacheConfig,
) -> Result<Option<Box<VrlProgram>>, ResponseCacheError> {
    config
        .scope
        .as_ref()
        .map(|scope| {
            scope
                .expression
                .compile_expression(None)
                .map(Box::new)
                .map_err(|error| ResponseCacheError::ScopeCompile {
                    subgraph: subgraph.to_string(),
                    error: Box::new(error),
                })
        })
        .transpose()
}

fn resolve(
    all: &SubgraphCacheConfig,
    overrides: Option<&SubgraphCacheConfig>,
    has_all_scope: bool,
    own_scope: Option<Box<VrlProgram>>,
    invalidation: bool,
) -> Result<SubgraphPolicy, ResponseCacheError> {
    let enabled = overrides
        .and_then(|o| o.enabled)
        .or(all.enabled)
        .unwrap_or(true);
    let fallback_ttl = overrides.and_then(|o| o.fallback_ttl).or(all.fallback_ttl);
    let scope = match own_scope {
        Some(program) => PolicyScope::Own(program),
        None if has_all_scope => PolicyScope::All,
        None => PolicyScope::None,
    };
    let key_headers = overrides
        .and_then(|o| o.key_headers.as_ref())
        .or(all.key_headers.as_ref())
        .map(|names| {
            names
                .iter()
                .map(|name| {
                    HeaderName::from_bytes(name.as_bytes())
                        .map_err(|_| ResponseCacheError::InvalidKeyHeader(name.clone()))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_else(|| DEFAULT_KEY_HEADERS.to_vec());
    let flag = |field: fn(&crate::config::response_cache::IndexesConfig) -> Option<bool>| {
        overrides
            .and_then(|o| o.indexes.as_ref())
            .and_then(field)
            .or_else(|| all.indexes.as_ref().and_then(field))
            .unwrap_or(true)
    };
    let indexes = match invalidation {
        true => IndexSet {
            subgraph: flag(|i| i.subgraph),
            type_: flag(|i| i.type_),
            cache_tag: flag(|i| i.cache_tag),
            entity: flag(|i| i.entity),
            scope: flag(|i| i.scope) && !matches!(scope, PolicyScope::None),
        },
        false => IndexSet::NONE,
    };
    let missing_max_age = |config: &SubgraphCacheConfig| {
        config
            .cache_control
            .and_then(|cache_control| cache_control.missing_max_age)
    };
    let missing_max_age = overrides
        .and_then(missing_max_age)
        .or_else(|| missing_max_age(all))
        .unwrap_or_default();
    let missing_scope = |config: &SubgraphCacheConfig| {
        config
            .cache_control
            .and_then(|cache_control| cache_control.missing_scope)
    };
    let missing_scope = overrides
        .and_then(missing_scope)
        .or_else(|| missing_scope(all))
        .unwrap_or_default();
    Ok(SubgraphPolicy {
        enabled,
        fallback_ttl,
        scope,
        key_headers,
        indexes,
        missing_max_age,
        missing_scope,
        fingerprint: fingerprint(
            overrides
                .and_then(|o| o.scope.as_ref())
                .or(all.scope.as_ref()),
            missing_max_age,
            missing_scope,
            indexes,
        ),
    })
}

/// What an entry stored under other settings could get wrong: shared when it's now private, or
/// out of reach of an invalidation index that was off. Lifetimes are left out, and `key_headers`
/// are part of the key as they are.
fn fingerprint(
    scope: Option<&ScopeConfig>,
    missing_max_age: MissingMaxAge,
    missing_scope: MissingScope,
    indexes: IndexSet,
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    part(&mut hasher, &[missing_max_age as u8, missing_scope as u8]);
    let IndexSet {
        subgraph,
        type_,
        cache_tag,
        entity,
        scope: scope_index,
    } = indexes;
    part(
        &mut hasher,
        &[subgraph, type_, cache_tag, entity, scope_index].map(u8::from),
    );
    if let Some(scope) = scope {
        part(&mut hasher, scope.expression.as_bytes());
    }
    *hasher.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_replace_fields_of_all() {
        let config: ResponseCacheSubgraphsConfig = serde_json::from_value(serde_json::json!({
            "all": { "fallback_ttl": "60s", "key_headers": ["X-Tenant"], "scope": { "expression": ".request.jwt.claims.sub" }, "cache_control": { "missing_scope": "public" } },
            "accounts": { "enabled": false, "indexes": { "entity": false }, "cache_control": { "missing_max_age": "unlimited" } },
            "inventory": { "key_headers": [], "cache_control": { "missing_scope": "private" }, "scope": { "expression": "\"x\"" } }
        }))
        .unwrap();
        let (policies, all_scope) = SubgraphPolicies::from_config(&config, true).unwrap();
        assert!(all_scope.is_some());

        let products = policies.get("products");
        assert!(products.enabled);
        assert_eq!(products.fallback_ttl, Some(Duration::from_secs(60)));
        assert_eq!(
            products.key_headers,
            vec![HeaderName::from_static("x-tenant")]
        );
        assert!(matches!(products.scope, PolicyScope::All));

        let accounts = policies.get("accounts");
        assert!(!accounts.enabled);
        assert_eq!(accounts.fallback_ttl, Some(Duration::from_secs(60)));
        assert!(!accounts.indexes.entity && accounts.indexes.subgraph);
        assert!(products.indexes.entity);
        assert_eq!(accounts.missing_max_age, MissingMaxAge::Unlimited);
        assert_eq!(products.missing_max_age, MissingMaxAge::Zero);
        // each setting overrides on its own
        assert_eq!(accounts.missing_scope, MissingScope::Public);
        assert_eq!(
            policies.get("inventory").missing_scope,
            MissingScope::Private
        );

        // setting it replaces the default
        let (unset, _) = SubgraphPolicies::from_config(&Default::default(), false).unwrap();
        assert_eq!(unset.get("any").key_headers, DEFAULT_KEY_HEADERS);
        assert_eq!(unset.get("any").missing_scope, MissingScope::Private);
        // no endpoint, no indexes; no scope, no scope index
        assert_eq!(unset.get("any").indexes, IndexSet::NONE);
        let (unscoped, _) = SubgraphPolicies::from_config(&Default::default(), true).unwrap();
        assert_eq!(
            unscoped.get("any").indexes,
            IndexSet {
                scope: false,
                ..products.indexes
            }
        );
        assert!(products.indexes.scope);

        let inventory = policies.get("inventory");
        assert!(inventory.key_headers.is_empty());
        assert!(matches!(inventory.scope, PolicyScope::Own(_)));
    }

    #[test]
    fn the_fingerprint_changes_with_what_is_stored_and_how_its_purged() {
        let fingerprint = |all: serde_json::Value, invalidation: bool| {
            let config: ResponseCacheSubgraphsConfig =
                serde_json::from_value(serde_json::json!({ "all": all })).unwrap();
            let (policies, _) = SubgraphPolicies::from_config(&config, invalidation).unwrap();
            policies.get("products").fingerprint
        };
        let base = fingerprint(serde_json::json!({}), false);
        for all in [
            serde_json::json!({ "cache_control": { "missing_scope": "public" } }),
            serde_json::json!({ "cache_control": { "missing_max_age": "unlimited" } }),
            serde_json::json!({ "scope": { "expression": "\"a\"" } }),
        ] {
            assert_ne!(base, fingerprint(all.clone(), false), "{all}");
        }
        assert_ne!(
            fingerprint(
                serde_json::json!({ "scope": { "expression": "\"a\"" } }),
                false
            ),
            fingerprint(
                serde_json::json!({ "scope": { "expression": "\"b\"" } }),
                false
            ),
        );
        // the invalidation indexes: all of them, then one
        let indexed = fingerprint(serde_json::json!({}), true);
        assert_ne!(base, indexed);
        for index in ["subgraph", "type", "cache_tag", "entity"] {
            let off = serde_json::json!({ "indexes": { index: false } });
            assert_ne!(indexed, fingerprint(off, true), "{index}");
        }
        // lifetimes and settings at their defaults don't flush anything
        for all in [
            serde_json::json!({ "fallback_ttl": "5s" }),
            serde_json::json!({ "enabled": true }),
            serde_json::json!({ "cache_control": { "missing_scope": "private" } }),
        ] {
            assert_eq!(base, fingerprint(all.clone(), false), "{all}");
        }
    }
}
