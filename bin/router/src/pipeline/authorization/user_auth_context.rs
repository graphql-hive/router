use crate::executor::execution::client_request_details::JwtRequestDetails;
use crate::executor::introspection::schema::SchemaMetadata;
use crate::pipeline::authorization::metadata::{
    AuthorizationMetadata, AuthorizationRule, FieldRulesMap, PolicyAndGroup, PolicyId,
    PolicyInterner, RequiredPolicies, RequiredScopes, ScopeAndGroup, ScopeId, ScopeInterner,
    TypeFieldRulesMap, TypeRulesMap,
};
use crate::query_planner::federation_spec::authorization::NameGroups;
use crate::query_planner::federation_spec::authorization::{
    AuthenticatedDirective, RequiresScopesDirective,
};
use crate::query_planner::federation_spec::directives::PolicyDirective;
use crate::query_planner::state::supergraph_state::{SupergraphDefinition, SupergraphState};
use crate::sdl::Kind;
use ahash::{HashMap, HashSet};

/// Authorization context for a single incoming request.
#[derive(Debug)]
pub struct UserAuthContext {
    pub is_authenticated: bool,
    pub scope_ids: HashSet<ScopeId>,
    /// Policies granted for this request, as decided by a coprocessor or a plugin.
    pub granted_policy_ids: HashSet<PolicyId>,
}

impl UserAuthContext {
    /// Creates a context from who sent the request: what the `jwt` module found, or what a
    /// plugin or a coprocessor set. Unknown scopes are silently ignored.
    pub fn new<'a>(
        is_authenticated: bool,
        scopes: impl IntoIterator<Item = &'a str>,
        auth_metadata: &AuthorizationMetadata,
    ) -> Self {
        Self {
            is_authenticated,
            scope_ids: scopes
                .into_iter()
                .filter_map(|s| auth_metadata.scopes.get(s))
                .collect(),
            granted_policy_ids: HashSet::default(),
        }
    }

    /// Creates a context from what the `jwt` module found
    pub fn from_jwt(
        jwt_request_details: &JwtRequestDetails,
        auth_metadata: &AuthorizationMetadata,
    ) -> Self {
        match jwt_request_details {
            JwtRequestDetails::Authenticated { scopes, .. } => Self::new(
                true,
                scopes.iter().flatten().map(String::as_str),
                auth_metadata,
            ),
            JwtRequestDetails::Unauthenticated => Self::new(false, [], auth_metadata),
        }
    }

    /// Records the policies that were granted for this request.
    /// Policies unknown to the schema are silently ignored.
    pub fn with_granted_policies<'a>(
        mut self,
        granted_policies: impl IntoIterator<Item = &'a str>,
        auth_metadata: &AuthorizationMetadata,
    ) -> Self {
        self.granted_policy_ids = granted_policies
            .into_iter()
            .filter_map(|policy| auth_metadata.policies.get(policy))
            .collect();

        self
    }
}

/// Errors that can occur during authorization metadata construction.
#[derive(thiserror::Error, Debug)]
pub enum AuthorizationMetadataError {
    #[error("Invalid scope value: {0}")]
    InvalidScopeValue(String),
    #[error("Invalid @requiresScopes(scope:) argument: {0}")]
    InvalidRequiresScopesArgs(String),
    #[error("Duplicate @requiresScopes directives found")]
    DuplicateRequiresScopesDirective,
    #[error("Invalid policy value: {0}")]
    InvalidPolicyValue(String),
    #[error("Invalid @policy(policies:) argument: {0}")]
    InvalidPolicyArgs(String),
    #[error("Duplicate @policy directives found")]
    DuplicatePolicyDirective,
}

impl AuthorizationMetadata {
    /// Builds authorization metadata from the supergraph schema.
    /// Called once at router startup to extract and normalize all authorization directives.
    pub fn build(
        supergraph: &SupergraphState,
        schema_metadata: &SchemaMetadata,
    ) -> Result<Self, AuthorizationMetadataError> {
        let mut type_rules = HashMap::default();
        let mut field_rules = HashMap::default();
        let mut scopes = ScopeInterner::new();
        let mut policies = PolicyInterner::new();

        for type_def in supergraph.definitions.values() {
            Self::process_type_definition(
                type_def,
                &mut type_rules,
                &mut field_rules,
                &mut scopes,
                &mut policies,
            )?;
        }
        Self::inherit_implementation_rules(
            supergraph,
            schema_metadata,
            &type_rules,
            &mut field_rules,
        );

        // Compute which types have any auth rules in their subtree
        let type_has_any_auth = Self::compute_type_auth_metadata(
            &supergraph.definitions,
            schema_metadata,
            &type_rules,
            &field_rules,
        );

        Ok(Self {
            type_rules,
            field_rules,
            scopes,
            policies,
            type_has_any_auth,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.type_rules.is_empty() && self.field_rules.is_empty()
    }

    pub fn has_policies(&self) -> bool {
        !self.policies.is_empty()
    }

    /// Computes whether each type has auth rules in its subtree.
    fn compute_type_auth_metadata(
        definitions: &ahash::HashMap<&str, SupergraphDefinition>,
        schema_metadata: &SchemaMetadata,
        type_rules: &TypeRulesMap,
        field_rules: &TypeFieldRulesMap,
    ) -> HashMap<String, bool> {
        let mut result = HashMap::default();
        // one set for all types, cleared in between, borrowing names from the schema
        let mut visited = HashSet::default();

        for type_name in definitions.keys() {
            visited.clear();
            let has_auth = Self::type_has_any_auth_recursive(
                type_name,
                schema_metadata,
                type_rules,
                field_rules,
                &mut visited,
            );
            result.insert(type_name.to_string(), has_auth);
        }

        result
    }

    fn type_has_any_auth_recursive<'s>(
        type_name: &'s str,
        schema_metadata: &'s SchemaMetadata,
        type_rules: &TypeRulesMap,
        field_rules: &TypeFieldRulesMap,
        visited: &mut HashSet<&'s str>,
    ) -> bool {
        if !visited.insert(type_name) {
            return false;
        }

        if type_rules.contains_key(type_name) {
            return true;
        }

        if field_rules
            .get(type_name)
            .is_some_and(|fields_map| !fields_map.is_empty())
        {
            return true;
        }

        // look for implementing types (for interfaces and unions)
        if let Some(implementing_types) = schema_metadata.get_possible_types(type_name) {
            for implementing_type in implementing_types {
                if Self::type_has_any_auth_recursive(
                    implementing_type,
                    schema_metadata,
                    type_rules,
                    field_rules,
                    visited,
                ) {
                    return true;
                }
            }
        }

        if let Some(type_fields) = schema_metadata.get_type_fields(type_name) {
            for field_info in type_fields.values() {
                if Self::type_has_any_auth_recursive(
                    field_info.output_type_name,
                    schema_metadata,
                    type_rules,
                    field_rules,
                    visited,
                ) {
                    return true;
                }
            }
        }

        false
    }

    /// Makes an interface's fields require what the objects behind them do: the object field's
    /// rule and the object type's. `{ node { secret } }` reads `Doc.secret` as much as
    /// `... on Doc { secret }` does, but only `Node.secret`'s rule is checked for it.
    ///
    /// Composition copies these to the interface itself since `@theguild/federation-composition`
    /// 0.21.0 and Apollo's fix for GHSA-mx7m-j9xf-62hw. This is for the supergraphs that don't
    /// have them, others stay as they are. Like there, only objects pass their rules on, not
    /// interfaces that implement the interface.
    ///
    /// Composition puts an object type's rule on the interface type, here it's on the
    /// interface's fields. They hold the data, and a client allowed to read just one of the
    /// types can still ask for that one with a fragment.
    fn inherit_implementation_rules(
        supergraph: &SupergraphState,
        schema_metadata: &SchemaMetadata,
        type_rules: &TypeRulesMap,
        field_rules: &mut TypeFieldRulesMap,
    ) {
        if type_rules.is_empty() && field_rules.is_empty() {
            return;
        }
        for interface in supergraph.definitions.values() {
            if interface.kind != Kind::Interface {
                continue;
            }
            // `@join__implements` has the types the public schema leaves out, a supergraph
            // written by hand may only have `implements`
            let joined = supergraph.all_possible_types(interface.name);
            let written = schema_metadata.possible_types.of(interface.name);
            let mut objects: Vec<&str> = (joined.into_iter().flatten().copied())
                .chain(written)
                .filter(|name| type_rules.contains_key(*name) || field_rules.contains_key(*name))
                .filter(|name| {
                    let definition = supergraph.definitions.get(name);
                    definition.is_some_and(|definition| definition.kind == Kind::Object)
                })
                .collect();
            objects.sort_unstable();
            objects.dedup();
            if objects.is_empty() {
                continue;
            }
            let interface_rule = type_rules.get(interface.name);
            for field_name in interface.fields.keys() {
                let rule_of = |type_name| field_rules.get(type_name)?.get(*field_name);
                let mut rule = rule_of(interface.name).cloned().unwrap_or_default();
                let mut added = false;
                for object in &objects {
                    let object_rules = [type_rules.get(*object), rule_of(object)];
                    for object_rule in object_rules.into_iter().flatten() {
                        added |= rule.require(object_rule, interface_rule);
                    }
                }
                if added {
                    field_rules
                        .entry(interface.name.to_string())
                        .or_default()
                        .insert(field_name.to_string(), rule);
                }
            }
        }
    }

    /// Processes a type definition, extracting authorization rules for the type and its fields.
    fn process_type_definition(
        type_def: &SupergraphDefinition,
        type_rules: &mut TypeRulesMap,
        field_rules: &mut TypeFieldRulesMap,
        scopes_interner: &mut ScopeInterner,
        policies_interner: &mut PolicyInterner,
    ) -> Result<(), AuthorizationMetadataError> {
        // unions and input objects have no output rules of their own
        let maybe_fields = match type_def.kind {
            Kind::Scalar | Kind::Enum => None,
            Kind::Object | Kind::Interface => Some(&type_def.fields),
            Kind::Union | Kind::InputObject => return Ok(()),
        };
        let type_name = type_def.name;

        // Extract type-level rules
        if let Some(rule) = Self::extract_rule_from_directives(
            type_def.authenticated(),
            type_def.requires_scopes(),
            type_def.policy(),
            scopes_interner,
            policies_interner,
        )? {
            type_rules.insert(type_name.to_string(), rule);
        }

        // Extract field-level rules
        if let Some(fields) = maybe_fields {
            let mut type_field_rules = FieldRulesMap::default();
            for (field_name, field_def) in fields {
                let maybe_field_rules = Self::extract_rule_from_directives(
                    field_def.authenticated(),
                    field_def.requires_scopes(),
                    field_def.policy(),
                    scopes_interner,
                    policies_interner,
                )?;
                if let Some(rule) = maybe_field_rules {
                    type_field_rules.insert(field_name.to_string(), rule);
                }
            }

            if !type_field_rules.is_empty() {
                field_rules.insert(type_name.to_string(), type_field_rules);
            }
        }
        Ok(())
    }

    /// Extracts authorization rule from directives.
    fn extract_rule_from_directives(
        authenticated_directives: &[AuthenticatedDirective],
        requires_scopes_directives: &[RequiresScopesDirective],
        policy_directives: &[PolicyDirective],
        scopes_interner: &mut ScopeInterner,
        policies_interner: &mut PolicyInterner,
    ) -> Result<Option<AuthorizationRule>, AuthorizationMetadataError> {
        if requires_scopes_directives.len() > 1 {
            return Err(AuthorizationMetadataError::DuplicateRequiresScopesDirective);
        }

        if policy_directives.len() > 1 {
            return Err(AuthorizationMetadataError::DuplicatePolicyDirective);
        }

        let scopes = requires_scopes_directives
            .first()
            .map(|directive| Self::normalize_scopes_arg(&directive.scopes, scopes_interner))
            .transpose()?
            .flatten();

        let policies = policy_directives
            .first()
            .map(|directive| Self::normalize_policies_arg(&directive.policies, policies_interner))
            .transpose()?
            .flatten();

        let rule = AuthorizationRule {
            // `@requiresScopes` implies `@authenticated`, `@policy` does not.
            authenticated: !authenticated_directives.is_empty() || scopes.is_some(),
            scopes: scopes.into_iter().collect(),
            policies: policies.into_iter().collect(),
        };

        Ok((!rule.is_empty()).then_some(rule))
    }

    /// Normalizes the `scopes` argument of a `@requiresScopes` directive.
    /// Returns `None` when the argument requires nothing: an empty OR list (`[]`), or an empty
    /// AND group (`[[]]`), which every request satisfies.
    fn normalize_scopes_arg(
        value: &NameGroups,
        interner: &mut ScopeInterner,
    ) -> Result<Option<RequiredScopes>, AuthorizationMetadataError> {
        let groups = match value {
            NameGroups::Groups(groups) => groups,
            NameGroups::NotList(value) => {
                return Err(AuthorizationMetadataError::InvalidRequiresScopesArgs(
                    format!("expected a list, got '{value}'"),
                ))
            }
            NameGroups::GroupNotList => {
                return Err(AuthorizationMetadataError::InvalidRequiresScopesArgs(
                    "expected a list for AND group".to_string(),
                ))
            }
            NameGroups::NotString(value) => {
                return Err(AuthorizationMetadataError::InvalidScopeValue(format!(
                    "expected scope to be a string, got: '{value}'"
                )))
            }
        };
        let or_groups = interned(groups, |name| interner.get_or_intern(name));
        Ok(or_groups.map(|groups| RequiredScopes(groups.into_iter().map(ScopeAndGroup).collect())))
    }

    /// Normalizes the `policies` argument of a `@policy` directive, like `normalize_scopes_arg`.
    fn normalize_policies_arg(
        value: &NameGroups,
        interner: &mut PolicyInterner,
    ) -> Result<Option<RequiredPolicies>, AuthorizationMetadataError> {
        let groups = match value {
            NameGroups::Groups(groups) => groups,
            NameGroups::NotList(value) => {
                return Err(AuthorizationMetadataError::InvalidPolicyArgs(format!(
                    "expected a list, got '{value}'"
                )))
            }
            NameGroups::GroupNotList => {
                return Err(AuthorizationMetadataError::InvalidPolicyArgs(
                    "expected a list for AND group".to_string(),
                ))
            }
            NameGroups::NotString(value) => {
                return Err(AuthorizationMetadataError::InvalidPolicyValue(format!(
                    "expected policy to be a string, got: '{value}'"
                )))
            }
        };
        let or_groups = interned(groups, |name| interner.get_or_intern(name));
        Ok(or_groups
            .map(|groups| RequiredPolicies(groups.into_iter().map(PolicyAndGroup).collect())))
    }
}

/// Each AND group interned and sorted, the groups sorted. `None` when it requires nothing: no
/// groups, or an empty one.
fn interned<Id: Ord>(
    groups: &[Vec<String>],
    mut intern: impl FnMut(&str) -> Id,
) -> Option<Vec<Vec<Id>>> {
    if groups.is_empty() || groups.iter().any(Vec::is_empty) {
        return None;
    }
    let mut groups: Vec<Vec<Id>> = groups
        .iter()
        .map(|group| {
            let mut ids: Vec<Id> = group.iter().map(|name| intern(name)).collect();
            ids.sort();
            ids
        })
        .collect();
    groups.sort();
    Some(groups)
}
