use std::collections::HashSet;

use graphql_tools::{
    ast::{OperationVisitor, OperationVisitorContext},
    static_graphql::query::{OperationDefinition, Selection, SelectionSet},
    validation::{
        rules::{ValidationRule, ValidationVisitor},
        utils::{ValidationError, ValidationErrorContext},
    },
};

/// Rejects every `@defer` a subscription reaches, but a literal `@defer(if: false)`, which never
/// defers anything: clients put it on fragments they share with queries. One on the root type is
/// left to `DeferDirectiveOnRootField`, so it's reported once. It only looks at the document, so
/// its result is cached with the rest of validation.
pub struct DeferInSubscriptionRule;

impl ValidationRule for DeferInSubscriptionRule {
    fn error_code(&self) -> &'static str {
        "DEFER_IN_SUBSCRIPTION"
    }

    fn visitor<'doc>(&self) -> ValidationVisitor<'doc> {
        Box::new(DeferInSubscriptionVisitor {
            walked_fragments: HashSet::new(),
        })
    }
}

struct DeferInSubscriptionVisitor {
    /// Fragments already looked at, and whether at the root type, a `@defer` in one is reported
    /// once.
    walked_fragments: HashSet<(String, bool)>,
}

impl<'doc> OperationVisitor<'doc, ValidationErrorContext> for DeferInSubscriptionVisitor {
    fn enter_operation_definition(
        &mut self,
        context: &mut OperationVisitorContext<'doc>,
        user_context: &mut ValidationErrorContext,
        operation: &OperationDefinition,
    ) {
        if let OperationDefinition::Subscription(subscription) = operation {
            self.walk(context, user_context, &subscription.selection_set, true);
        }
    }
}

impl DeferInSubscriptionVisitor {
    fn walk(
        &mut self,
        context: &OperationVisitorContext,
        user_context: &mut ValidationErrorContext,
        set: &SelectionSet,
        // no field crossed yet, still on the subscription type
        at_root: bool,
    ) {
        for selection in &set.items {
            for directive in selection.directives() {
                let never_defers = directive.arguments.iter().any(|(name, value)| {
                    name == "if"
                        && matches!(
                            value,
                            graphql_tools::static_graphql::query::Value::Boolean(false)
                        )
                });
                if directive.name == "defer" && !at_root && !never_defers {
                    user_context.report_error(ValidationError {
                        locations: vec![directive.position],
                        message: "`@defer` is not supported in subscriptions.".to_string(),
                        error_code: "DEFER_IN_SUBSCRIPTION",
                    });
                }
            }
            match selection {
                Selection::Field(field) => {
                    self.walk(context, user_context, &field.selection_set, false)
                }
                Selection::InlineFragment(fragment) => {
                    self.walk(context, user_context, &fragment.selection_set, at_root)
                }
                Selection::FragmentSpread(spread) => {
                    if !self
                        .walked_fragments
                        .insert((spread.fragment_name.clone(), at_root))
                    {
                        continue;
                    }
                    if let Some(fragment) =
                        context.known_fragments.get(spread.fragment_name.as_str())
                    {
                        self.walk(context, user_context, &fragment.selection_set, at_root);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use graphql_tools::parser::{parse_query, parse_schema};
    use graphql_tools::validation::validate::{validate, ValidationPlan};

    use super::DeferInSubscriptionRule;

    fn errors(query: &str) -> usize {
        let schema = parse_schema::<String>(
            "type Query { me: User } type Subscription { onUser: User } type User { a: Int b: Int }",
        )
        .unwrap()
        .into_static();
        let query = parse_query::<String>(query).unwrap().into_static();
        let plan = ValidationPlan::from(vec![Box::new(DeferInSubscriptionRule) as Box<_>]);
        validate(&schema, &query, &plan).len()
    }

    #[test]
    fn rejects_any_defer_in_a_subscription() {
        assert_eq!(errors("subscription { onUser { ... @defer { a } } }"), 1);
        // with a variable `if`, or skipped, it's still rejected
        assert_eq!(
            errors("subscription ($d: Boolean!) { onUser { ... @defer(if: $d) { a } ... @include(if: $d) @defer(if: $d) { b } } }"),
            2
        );
    }

    #[test]
    fn a_literal_false_never_defers() {
        // like in a fragment shared with queries
        let query =
            "subscription { onUser { ...F } } fragment F on User { ... @defer(if: false) { a } }";
        assert_eq!(errors(query), 0);
    }

    #[test]
    fn leaves_the_root_type_to_the_root_field_rule() {
        // that one reports it, once is enough
        assert_eq!(errors("subscription { ... @defer { onUser { a } } }"), 0);
        assert_eq!(
            errors(
                "subscription { ...R } fragment R on Subscription { ... @defer { onUser { a } } }"
            ),
            0
        );
        // past a field it's this rule's
        assert_eq!(
            errors("subscription { ... { onUser { ... @defer { a } } } }"),
            1
        );
    }

    #[test]
    fn rejects_a_defer_in_a_fragment_once() {
        let query = "subscription { onUser { ...F } other: onUser { ...F } } fragment F on User { ... @defer { a } }";
        assert_eq!(errors(query), 1);
    }

    #[test]
    fn leaves_queries_alone() {
        let query = "query { me { ...F } } subscription { onUser { a } } fragment F on User { ... @defer { a } }";
        assert_eq!(errors(query), 0);
    }
}
