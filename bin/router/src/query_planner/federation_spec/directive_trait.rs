use graphql_tools::parser::schema::Directive;

pub trait FederationDirective {
    fn directive_name() -> &'static str;
    fn is(directive: &Directive<'_, String>) -> bool {
        Self::directive_name() == directive.name
    }
    fn parse(directive: &Directive<'_, String>) -> Self
    where
        Self: Sized;
    /// The order directives of this kind are kept in on one definition. The order they're
    /// written in, unless the directive says otherwise.
    fn sort_order(&self, _other: &Self) -> std::cmp::Ordering {
        std::cmp::Ordering::Equal
    }
}
