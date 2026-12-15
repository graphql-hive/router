use crate::sdl::Dir;

pub trait FederationDirective<'s>: Sized {
    fn directive_name() -> &'static str;
    fn is(directive: &Dir<'s>) -> bool {
        Self::directive_name() == directive.name
    }
    fn parse(directive: &Dir<'s>) -> Self;
    /// The order directives of this kind are kept in on one definition. The order they're
    /// written in, unless the directive says otherwise.
    fn sort_order(&self, _other: &Self) -> std::cmp::Ordering {
        std::cmp::Ordering::Equal
    }
}
