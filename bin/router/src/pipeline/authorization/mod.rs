//! Authorization for GraphQL operations.
//!
//! The rules come from the schema's directives, read once per supergraph (`metadata`). Each
//! request's operation is walked with those rules (`filter_unauthorized`). A denied non-null
//! field nulls its nearest nullable parent. The denied paths are written as null in the
//! response, and the fields the request goes without everywhere are left out of the plan.

#[cfg(test)]
mod tests;

pub mod metadata;
pub mod user_auth_context;

use std::collections::HashSet;

use crate::pipeline::authorization::user_auth_context::UserAuthContext;
use crate::pipeline::error::PipelineError;
use crate::pipeline::normalize::GraphQLNormalizationPayload;
use crate::utils::StrByAddr;

use crate::config::HiveRouterConfig;
use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::introspection::schema::SchemaMetadata;
use crate::executor::operation_filter::{
    filter_doc, FilterTarget, OperationFilterOutput, Selection, SkippedSelections,
};
use crate::executor::response::graphql_error::GraphQLError;
use crate::pipeline::authorization::metadata::{AuthorizationMetadata, AuthorizationRule};
use ahash::HashMap;

/// Error representing an unauthorized field access.
///
/// Contains the path from the root of the operation to the unauthorized field,
/// allowing clients to understand exactly which part of their query failed authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationError {
    /// Dot-separated path from root to unauthorized field (e.g., "user.posts.title")
    pub path: String,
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
    /// Off when `@authenticated`/`@requiresScopes` aren't enforced
    /// (`authorization.directives.skip_authentication_rules_without_jwt` without the `jwt` module).
    /// `@policy` is decided outside of the router and stays enforced either way.
    enforce_authentication_rules: bool,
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
        if self.enforce_authentication_rules {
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

/// The operation the request runs, as the operation filter walks it
fn filter_target(normalized_payload: &GraphQLNormalizationPayload) -> FilterTarget<'_> {
    FilterTarget {
        doc: normalized_payload.doc(),
        operation_name: normalized_payload.operation_identity.name.as_deref(),
        root_type_name: &normalized_payload.root_type_name,
        defer: normalized_payload.may_defer,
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

    filter_doc(
        schema_metadata,
        filter_target(normalized_payload),
        variable_payload,
        // A skipped field's policy isn't needed by this request.
        SkippedSelections::Ignore,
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

pub fn filter_unauthorized<'op>(
    normalized_payload: &'op GraphQLNormalizationPayload,
    auth_metadata: &AuthorizationMetadata,
    schema_metadata: &'op SchemaMetadata,
    variable_payload: &'op CoerceVariablesPayload,
    // who sent the request, and the `@policy` policies a coprocessor or a plugin granted
    user_context: &UserAuthContext,
    // `false` skips `@authenticated`/`@requiresScopes`; `@policy` stays enforced either way
    enforce_authentication_rules: bool,
) -> Result<Option<OperationFilterOutput<'op>>, PipelineError> {
    if auth_metadata.is_empty() {
        return Ok(None);
    }

    // Early exit if authenticated users satisfy all rules
    if user_context.is_authenticated
        && auth_metadata.scopes.is_empty()
        && !auth_metadata.has_policies()
    {
        return Ok(None);
    }

    // Walk the operation and decide on each field and fragment. The filter bubbles a denied
    // non-null field up to its nearest nullable parent.

    let mut checker = AuthorizationChecker {
        auth_metadata,
        user_context,
        enforce_authentication_rules,
        cache: HashMap::default(),
    };

    let operation_filter_output = filter_doc(
        schema_metadata,
        filter_target(normalized_payload),
        variable_payload,
        // A field denied where `@skip` or `@include` leaves it out is still left out of the
        // plan, so the plan doesn't depend on the variables.
        SkippedSelections::Walk,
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

    // without errors there can still be fields to leave out of the plan: denied ones that
    // `@skip`/`@include` leave out of this request
    if operation_filter_output.errors.is_empty()
        && operation_filter_output.rejected_fields.is_empty()
    {
        return Ok(None);
    }
    Ok(Some(operation_filter_output))
}
