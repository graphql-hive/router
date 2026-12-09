//! Authorization pipeline for GraphQL operations
//!
//! This module implements a three-phase authorization algorithm:
//! 1. **Metadata Phase** - Parse and store authorization rules from the schema
//! 2. **Analysis Phase** - Traverse operations, check authorization, apply null bubbling
//! 3. **Reconstruction Phase** - Rebuild operations/plans with unauthorized fields removed

#[cfg(test)]
mod tests;

pub mod metadata;
pub mod user_auth_context;

use std::collections::HashSet;
use std::sync::Arc;

use crate::pipeline::authorization::user_auth_context::UserAuthContext;
use crate::pipeline::error::{ClientPipelineError, InternalPipelineError, PipelineError};
use crate::pipeline::normalize::GraphQLNormalizationPayload;
use crate::pipeline::nullify::rebuilder::rebuild_nulled_operation;
use crate::pipeline::trie::Trie;
use crate::utils::StrByAddr;

use crate::config::authorization::UnauthorizedMode;
use crate::config::HiveRouterConfig;
use crate::executor::execution::client_request_details::JwtRequestDetails;
use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::introspection::schema::SchemaMetadata;
use crate::executor::operation_filter::{filter_doc, OperationFilterOutput, Selection};
use crate::executor::projection::plan::ProjectionPlan;
use crate::executor::response::graphql_error::GraphQLError;
use crate::pipeline::authorization::metadata::{AuthorizationMetadata, AuthorizationRule};
use crate::query_planner::ast::operation::OperationDefinition;
use crate::telemetry::logging::targets;
use ahash::HashMap;

use crate::telemetry::traces::spans::graphql::GraphQLAuthorizeSpan;

/// Error representing an unauthorized field access.
///
/// Contains the path from the root of the operation to the unauthorized field,
/// allowing clients to understand exactly which part of their query failed authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationError {
    /// Dot-separated path from root to unauthorized field (e.g., "user.posts.title")
    pub path: String,
}

/// The result of authorization enforcement on a GraphQL operation.
#[derive(Debug)]
pub enum AuthorizationDecision {
    /// The operation is fully authorized. Continue with the original operation.
    NoChange,
    /// The operation was modified to remove unauthorized parts. Continue with the new operation.
    Modified {
        new_operation_definition: OperationDefinition,
        new_projection_plan: Arc<ProjectionPlan>,
        errors: Vec<AuthorizationError>,
    },
    /// The operation should be aborted due to unauthorized access and reject mode being enabled.
    Reject { errors: Vec<AuthorizationError> },
}

impl From<&AuthorizationError> for GraphQLError {
    fn from(auth_error: &AuthorizationError) -> Self {
        GraphQLError::from_message_and_code(
            "Unauthorized field or type",
            "UNAUTHORIZED_FIELD_OR_TYPE",
        )
        .add_affected_path(&auth_error.path)
    }
}

impl From<&GraphQLError> for AuthorizationError {
    fn from(error: &GraphQLError) -> Self {
        AuthorizationError {
            path: error.extensions.affected_path.clone().unwrap_or_default(),
        }
    }
}

fn unauthorized_error() -> GraphQLError {
    GraphQLError::from_message_and_code("Unauthorized field or type", "UNAUTHORIZED_FIELD_OR_TYPE")
}

struct AuthorizationChecker<'a, 'op> {
    auth_metadata: &'a AuthorizationMetadata,
    user_context: &'a UserAuthContext,
    /// When JWT authentication is not configured there is no way for a request to
    /// authenticate, so `@authenticated`/`@requiresScopes` are not enforced.
    /// `@policy` is decided outside of the router and stays enforced either way.
    enforce_jwt_rules: bool,
    cache: HashMap<StrByAddr<'op>, bool>,
}

impl<'op> AuthorizationChecker<'_, 'op> {
    /// Returns `true` if this type (or any field/nested type under it) has authorization
    /// rules that need to be checked.
    /// When `false`, everything under this type can be skipped.
    fn parent_has_auth(&self, parent_type_name: &str) -> bool {
        self.auth_metadata
            .type_has_any_auth
            .get(parent_type_name)
            .copied()
            .unwrap_or(true)
    }

    fn is_type_authorized(&mut self, type_name: &'op str) -> bool {
        let key = StrByAddr(type_name);

        if let Some(&authorized) = self.cache.get(&key) {
            return authorized;
        }

        let authorized = self
            .auth_metadata
            .type_rules
            .get(type_name)
            .is_none_or(|rule| self.is_rule_satisfied(rule));

        self.cache.insert(key, authorized);

        authorized
    }

    fn is_field_authorized(&self, type_name: &str, field_name: &str) -> bool {
        let Some(rule) = self
            .auth_metadata
            .field_rules
            .get(type_name)
            .and_then(|fields| fields.get(field_name))
        else {
            return true;
        };

        self.is_rule_satisfied(rule)
    }

    fn is_rule_satisfied(&self, rule: &AuthorizationRule) -> bool {
        if self.enforce_jwt_rules {
            if rule.authenticated && !self.user_context.is_authenticated {
                return false;
            }

            if let Some(scopes) = &rule.scopes {
                let has_scopes = scopes.0.iter().any(|and_group| {
                    and_group
                        .0
                        .iter()
                        .all(|scope_id| self.user_context.scope_ids.contains(scope_id))
                });

                if !has_scopes {
                    return false;
                }
            }
        }

        if let Some(policies) = &rule.policies {
            let has_policies = policies.0.iter().any(|and_group| {
                and_group
                    .0
                    .iter()
                    .all(|policy_id| self.user_context.granted_policy_ids.contains(policy_id))
            });

            if !has_policies {
                return false;
            }
        }

        true
    }
}

/// Collects the `@policy` policies the given operation depends on.
///
/// The result is handed to coprocessors (through the request context) so they can
/// decide which of them are granted, before authorization is enforced.
pub fn collect_required_policies(
    router_config: &HiveRouterConfig,
    normalized_payload: &GraphQLNormalizationPayload,
    auth_metadata: &AuthorizationMetadata,
    schema_metadata: &SchemaMetadata,
    variable_payload: &CoerceVariablesPayload,
) -> Result<HashSet<String>, PipelineError> {
    if !router_config.authorization.directives.enabled || !auth_metadata.has_policies() {
        return Ok(HashSet::new());
    }

    let mut required: HashSet<String> = HashSet::new();

    let mut collect = |rule: Option<&AuthorizationRule>| {
        let Some(policies) = rule.and_then(|rule| rule.policies.as_ref()) else {
            return;
        };

        for and_group in &policies.0 {
            for policy_id in &and_group.0 {
                required.insert(auth_metadata.policies.resolve(policy_id).to_string());
            }
        }
    };

    let doc = operation_doc(normalized_payload)?;
    filter_doc(
        schema_metadata,
        doc,
        normalized_payload.operation_identity.name.as_deref(),
        &normalized_payload.root_type_name,
        variable_payload,
        |selection| {
            match selection {
                Selection::Field(field) => {
                    collect(auth_metadata.type_rules.get(field.parent_type_name));
                    collect(
                        auth_metadata
                            .field_rules
                            .get(field.parent_type_name)
                            .and_then(|fields| fields.get(field.field_name)),
                    );
                    collect(auth_metadata.type_rules.get(field.output_type_name));
                }
                Selection::Fragment(fragment) => {
                    collect(auth_metadata.type_rules.get(fragment.type_condition));
                }
            }

            // This pass only observes the operation, it never filters it.
            selection.keep()
        },
    )?;

    Ok(required)
}

/// Main entry point for authorization enforcement.
///
/// Checks if authorization is enabled and delegates to the authorization pipeline
/// if needed. Returns a decision indicating whether the operation should proceed
/// unchanged, be modified, or be rejected.
pub fn enforce_operation_authorization(
    router_config: &HiveRouterConfig,
    normalized_payload: &Arc<GraphQLNormalizationPayload>,
    auth_metadata: &AuthorizationMetadata,
    schema_metadata: &SchemaMetadata,
    variable_payload: &CoerceVariablesPayload,
    jwt_request_details: &JwtRequestDetails,
    granted_policies: &HashSet<String>,
) -> Result<(Arc<GraphQLNormalizationPayload>, Vec<AuthorizationError>), PipelineError> {
    if !router_config.authorization.directives.enabled {
        return Ok((normalized_payload.clone(), vec![]));
    }

    // Without JWT authentication there is nothing to enforce, unless the schema also
    // carries `@policy` requirements, which are resolved externally.
    if !router_config.jwt.enabled && !auth_metadata.has_policies() {
        return Ok((normalized_payload.clone(), vec![]));
    }

    let span = GraphQLAuthorizeSpan::new();
    let _guard = span.span.enter();

    let reject_mode =
        router_config.authorization.directives.unauthorized.mode == UnauthorizedMode::Reject;

    let decision = apply_authorization_to_operation(
        normalized_payload,
        auth_metadata,
        schema_metadata,
        variable_payload,
        jwt_request_details,
        granted_policies,
        router_config.jwt.enabled,
        reject_mode,
    )?;

    Ok(match decision {
        AuthorizationDecision::NoChange => (normalized_payload.clone(), vec![]),
        AuthorizationDecision::Modified {
            new_operation_definition,
            new_projection_plan,
            errors,
        } => (
            normalized_payload.with_operation(new_operation_definition, new_projection_plan),
            errors,
        ),
        AuthorizationDecision::Reject { errors } => {
            return Err(ClientPipelineError::AuthorizationFailed(errors).into());
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub fn apply_authorization_to_operation(
    normalized_payload: &GraphQLNormalizationPayload,
    auth_metadata: &AuthorizationMetadata,
    schema_metadata: &SchemaMetadata,
    variable_payload: &CoerceVariablesPayload,
    jwt_request_details: &JwtRequestDetails,
    // The `@policy` policies granted for this request by a coprocessor or a plugin.
    granted_policies: &HashSet<String>,
    // When JWT authentication is not configured there is no way for a request to
    // authenticate, so `@authenticated`/`@requiresScopes` are not enforced.
    // `@policy` is decided outside of the router and stays enforced either way.
    enforce_jwt_rules: bool,
    reject_mode: bool,
) -> Result<AuthorizationDecision, PipelineError> {
    let Some(operation_filter_output) = filter_unauthorized(
        normalized_payload,
        auth_metadata,
        schema_metadata,
        variable_payload,
        jwt_request_details,
        granted_policies,
        enforce_jwt_rules,
    )?
    else {
        return Ok(AuthorizationDecision::NoChange);
    };

    let errors: Vec<AuthorizationError> = operation_filter_output
        .errors
        .iter()
        .map(AuthorizationError::from)
        .collect();

    if reject_mode {
        tracing::warn!(target: targets::AUTHORIZATION, "request rejected due to unauthorized fields and reject mode being set");
        return Ok(AuthorizationDecision::Reject { errors });
    }

    // Phase 3: Reconstruct the operation without unauthorized paths

    let nulled_field_trie = Trie::from_paths(&operation_filter_output.rejected_paths);

    let new_operation =
        rebuild_nulled_operation(&normalized_payload.operation_for_plan, &nulled_field_trie);
    let new_projection_plan = normalized_payload
        .projection_plan
        .as_ref()
        .expect("authorization rules turn the normalization shortcut off")
        .rewrite(&nulled_field_trie);

    Ok(AuthorizationDecision::Modified {
        new_operation_definition: new_operation,
        new_projection_plan,
        errors,
    })
}

/// What this request may not see of the operation: the rejected paths, with an error each.
/// `None` when it may see all of it.
pub fn filter_unauthorized<'op>(
    normalized_payload: &'op GraphQLNormalizationPayload,
    auth_metadata: &AuthorizationMetadata,
    schema_metadata: &'op SchemaMetadata,
    variable_payload: &'op CoerceVariablesPayload,
    jwt_request_details: &JwtRequestDetails,
    granted_policies: &HashSet<String>,
    enforce_jwt_rules: bool,
) -> Result<Option<OperationFilterOutput<'op>>, PipelineError> {
    if auth_metadata.is_empty() {
        return Ok(None);
    }

    let user_context = UserAuthContext::from_jwt(jwt_request_details, auth_metadata)
        .with_granted_policies(granted_policies.iter().map(String::as_str), auth_metadata);

    // Early exit if authenticated users satisfy all rules
    if user_context.is_authenticated
        && auth_metadata.scopes.is_empty()
        && !auth_metadata.has_policies()
    {
        return Ok(None);
    }

    // Phase 1 & 2: Walk the operation, decide per-field/per-fragment
    // authorization, and let `OperationFilter` bubble non-null rejections up to
    // the nearest nullable ancestor.

    let mut checker = AuthorizationChecker {
        auth_metadata,
        user_context: &user_context,
        enforce_jwt_rules,
        cache: HashMap::default(),
    };

    let doc = operation_doc(normalized_payload)?;
    let operation_filter_output = filter_doc(
        schema_metadata,
        doc,
        normalized_payload.operation_identity.name.as_deref(),
        &normalized_payload.root_type_name,
        variable_payload,
        |selection| match selection {
            Selection::Field(field) => {
                if !checker.parent_has_auth(field.parent_type_name) {
                    return selection.keep();
                }

                let is_authorized = checker.is_type_authorized(field.parent_type_name)
                    && checker.is_field_authorized(field.parent_type_name, field.field_name)
                    && checker.is_type_authorized(field.output_type_name);

                if is_authorized {
                    selection.keep()
                } else {
                    selection.reject(unauthorized_error())
                }
            }
            Selection::Fragment(fragment) => {
                if !checker.parent_has_auth(fragment.parent_type_name) {
                    return selection.keep();
                }

                if checker.is_type_authorized(fragment.type_condition) {
                    selection.keep()
                } else {
                    selection.reject(unauthorized_error())
                }
            }
        },
    )?;

    if operation_filter_output.errors.is_empty() {
        return Ok(None);
    }
    Ok(Some(operation_filter_output))
}

/// The operation's parse, kept on the payload when authorization rules exist
fn operation_doc(
    payload: &GraphQLNormalizationPayload,
) -> Result<&crate::query_planner::planner::doc::Doc<'_>, PipelineError> {
    let parsed = payload.parsed.as_deref().ok_or_else(|| {
        PipelineError::from(InternalPipelineError::NotPortedYet(
            "authorization without the operation's parse",
        ))
    })?;
    Ok(parsed.doc())
}

/// The types and fields a request may not see, by name, for the planner to leave out of its
/// subgraph requests (see `op::mask_fields`)
#[derive(Debug, Default, Hash)]
pub struct DeniedRules {
    types: Vec<String>,
    /// (type, field)
    fields: Vec<(String, String)>,
}

impl DeniedRules {
    /// The rules of `auth_metadata` this request fails
    pub fn of(
        auth_metadata: &AuthorizationMetadata,
        jwt_request_details: &JwtRequestDetails,
        granted_policies: &HashSet<String>,
        enforce_jwt_rules: bool,
    ) -> Self {
        let user_context = UserAuthContext::from_jwt(jwt_request_details, auth_metadata)
            .with_granted_policies(granted_policies.iter().map(String::as_str), auth_metadata);
        let checker = AuthorizationChecker {
            auth_metadata,
            user_context: &user_context,
            enforce_jwt_rules,
            cache: HashMap::default(),
        };
        let mut types: Vec<String> = auth_metadata
            .type_rules
            .iter()
            .filter(|(_, rule)| !checker.is_rule_satisfied(rule))
            .map(|(ty, _)| ty.clone())
            .collect();
        let mut fields: Vec<(String, String)> = auth_metadata
            .field_rules
            .iter()
            .flat_map(|(ty, fields)| fields.iter().map(move |(field, rule)| (ty, field, rule)))
            .filter(|(_, _, rule)| !checker.is_rule_satisfied(rule))
            .map(|(ty, field, _)| (ty.clone(), field.clone()))
            .collect();
        types.sort_unstable();
        fields.sort_unstable();
        Self { types, fields }
    }

    /// Whether type `ty` (`field` `None`) or its field is denied
    pub fn denies(&self, ty: &str, field: Option<&str>) -> bool {
        match field {
            None => self.types.binary_search_by(|t| t.as_str().cmp(ty)).is_ok(),
            Some(field) => self
                .fields
                .binary_search_by(|(t, f)| (t.as_str(), f.as_str()).cmp(&(ty, field)))
                .is_ok(),
        }
    }

    /// For the plan cache key
    pub fn key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = xxhash_rust::xxh3::Xxh3::new();
        self.hash(&mut hasher);
        hasher.finish().max(1)
    }
}
