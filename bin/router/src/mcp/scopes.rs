//! Which scopes would fix a tool call's authorization errors, for the `insufficient_scope`
//! challenge. Only a denial that's all about `@requiresScopes` gets one: asking an MCP client to
//! log in again can't fix `@policy` or anything else.

use std::collections::{HashMap, HashSet};

use graphql_tools::{
    parser::parse_query,
    static_graphql::{query, schema},
};

use crate::{
    mcp::json_schema::TypeMap,
    pipeline::authorization::metadata::{AuthorizationMetadata, AuthorizationRule},
};

/// The scopes to add to `held`, or `None` when the denial isn't fixable with scopes.
/// `paths` are the errors' `affectedPath`s: response keys joined by dots.
pub fn missing_scopes(
    types: &TypeMap,
    root_type: &str,
    document: &str,
    auth: &AuthorizationMetadata,
    held: &[String],
    paths: &[&str],
) -> Option<Vec<String>> {
    let document = parse_query::<String>(document).ok()?.into_static();
    let mut fragments = HashMap::new();
    let mut operation = None;
    for definition in &document.definitions {
        match definition {
            query::Definition::Fragment(fragment) => {
                fragments.insert(fragment.name.as_str(), fragment);
            }
            query::Definition::Operation(op) => operation = Some(op),
        }
    }
    let selection_set = match operation? {
        query::OperationDefinition::Query(q) => &q.selection_set,
        query::OperationDefinition::Mutation(m) => &m.selection_set,
        query::OperationDefinition::SelectionSet(s) => s,
        query::OperationDefinition::Subscription(_) => return None,
    };
    let walker = Walker { types, fragments };

    let mut missing: Vec<String> = Vec::new();
    for path in paths {
        let fields = walker.resolve(root_type, selection_set, path);
        if fields.is_empty() {
            return None;
        }
        for (parent, field) in fields {
            let rules = [
                auth.field_rules.get(parent).and_then(|f| f.get(field)),
                walker
                    .return_type(parent, field)
                    .and_then(|t| auth.type_rules.get(t)),
            ];
            for rule in rules.into_iter().flatten() {
                for scope in cheapest_group(rule, auth, held)? {
                    if !missing.contains(&scope) {
                        missing.push(scope);
                    }
                }
            }
        }
    }
    (!missing.is_empty()).then_some(missing)
}

/// The scopes a rule still needs, from its group with the fewest missing ones. `None` when scopes
/// can't satisfy it (`@policy`).
fn cheapest_group(
    rule: &AuthorizationRule,
    auth: &AuthorizationMetadata,
    held: &[String],
) -> Option<Vec<String>> {
    if rule.policies.is_some() {
        return None;
    }
    let Some(required) = &rule.scopes else {
        // only `@authenticated`, the token covers it
        return Some(Vec::new());
    };
    required
        .0
        .iter()
        .map(|group| {
            group
                .0
                .iter()
                .map(|id| auth.scopes.resolve(id).to_string())
                .filter(|scope| !held.contains(scope))
                .collect::<Vec<_>>()
        })
        .min_by_key(Vec::len)
}

struct Walker<'a, 'b> {
    types: &'b TypeMap<'a>,
    fragments: HashMap<&'b str, &'b query::FragmentDefinition>,
}

impl<'a> Walker<'a, '_> {
    /// Every `(parent type, field)` the path can point to. Fragments on several types can give
    /// one response key more than one field.
    fn resolve<'s>(
        &'s self,
        root_type: &'s str,
        selection_set: &'s query::SelectionSet,
        path: &str,
    ) -> Vec<(&'s str, &'s str)> {
        let mut level = vec![(root_type, selection_set)];
        let mut found = Vec::new();
        let segments: Vec<&str> = path.split('.').collect();
        for (i, key) in segments.iter().enumerate() {
            let mut fields = Vec::new();
            for (parent, selection_set) in &level {
                self.fields_by_key(parent, selection_set, key, &mut HashSet::new(), &mut fields);
            }
            if i + 1 == segments.len() {
                found = fields
                    .iter()
                    .map(|(parent, field)| (*parent, field.name.as_str()))
                    .collect();
                break;
            }
            level = fields
                .iter()
                .filter_map(|(parent, field)| {
                    let next = self.return_type(parent, &field.name)?;
                    Some((next, &field.selection_set))
                })
                .collect();
        }
        found
    }

    fn fields_by_key<'s>(
        &'s self,
        parent: &'s str,
        selection_set: &'s query::SelectionSet,
        key: &str,
        visiting: &mut HashSet<&'s str>,
        out: &mut Vec<(&'s str, &'s query::Field)>,
    ) {
        for selection in &selection_set.items {
            match selection {
                query::Selection::Field(field) => {
                    if field.alias.as_ref().unwrap_or(&field.name) == key {
                        out.push((parent, field));
                    }
                }
                query::Selection::InlineFragment(inline) => {
                    let target = match &inline.type_condition {
                        Some(query::TypeCondition::On(name)) => name.as_str(),
                        None => parent,
                    };
                    self.fields_by_key(target, &inline.selection_set, key, visiting, out);
                }
                query::Selection::FragmentSpread(spread) => {
                    let name = spread.fragment_name.as_str();
                    let Some(fragment) = self.fragments.get(name) else {
                        continue;
                    };
                    if !visiting.insert(name) {
                        continue;
                    }
                    let query::TypeCondition::On(target) = &fragment.type_condition;
                    self.fields_by_key(target, &fragment.selection_set, key, visiting, out);
                    visiting.remove(name);
                }
            }
        }
    }

    /// The named type a field returns.
    fn return_type(&self, parent: &str, field: &str) -> Option<&'a str> {
        let mut field_type = &self.types.get(parent)?.field_by_name(field)?.field_type;
        loop {
            match field_type {
                schema::Type::NamedType(name) => return Some(name.as_str()),
                schema::Type::ListType(inner) | schema::Type::NonNullType(inner) => {
                    field_type = inner
                }
            }
        }
    }
}
