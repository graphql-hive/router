use super::directives::FederationDirective;
use crate::sdl::{unquote, Directive, Value};

/// What a `@requiresScopes(scopes:)` or `@policy(policies:)` argument holds: OR groups of AND
/// groups of names. The other variants say why it doesn't, the auth code turns them into errors.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum NameGroups {
    Groups(Vec<Vec<String>>),
    /// the argument isn't a list, as written in the schema
    NotList(String),
    /// one of the groups isn't a list
    GroupNotList,
    /// one of the names isn't a string, as written in the schema
    NotString(String),
}

impl NameGroups {
    fn read(value: Option<&Value<'_>>) -> Self {
        let Some(Value::List(groups)) = value else {
            return Self::NotList(value.map_or_else(|| "null".into(), |v| v.to_string()));
        };
        let mut read = Vec::with_capacity(groups.len());
        for group in groups.iter() {
            let Value::List(names) = group else {
                return Self::GroupNotList;
            };
            let mut group = Vec::with_capacity(names.len());
            for name in names.iter() {
                let Value::Str(raw) = name else {
                    return Self::NotString(name.to_string());
                };
                group.push(unquote(raw).into_owned());
            }
            read.push(group);
        }
        Self::Groups(read)
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct AuthenticatedDirective {}

impl AuthenticatedDirective {
    pub const NAME: &str = "authenticated";
}

impl FederationDirective<'_> for AuthenticatedDirective {
    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(_directive: &Directive<'_>) -> Self {
        Self {}
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RequiresScopesDirective {
    pub scopes: NameGroups,
}

impl RequiresScopesDirective {
    pub const NAME: &str = "requiresScopes";
}

impl FederationDirective<'_> for RequiresScopesDirective {
    fn directive_name() -> &'static str {
        Self::NAME
    }

    // only reads: the auth code validates the value and reports errors
    fn parse(directive: &Directive<'_>) -> Self {
        Self {
            scopes: NameGroups::read(directive.arg("scopes")),
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PolicyDirective {
    pub policies: NameGroups,
}

impl PolicyDirective {
    pub const NAME: &str = "policy";
}

impl FederationDirective<'_> for PolicyDirective {
    fn directive_name() -> &'static str {
        Self::NAME
    }

    // only reads, like `@requiresScopes`
    fn parse(directive: &Directive<'_>) -> Self {
        Self {
            policies: NameGroups::read(directive.arg("policies")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::NameGroups;

    fn read(scopes: &str) -> NameGroups {
        let text = format!("type Q {{ f: Int @requiresScopes(scopes: {scopes}) }}");
        let doc = crate::sdl::parse(&text).expect("parses");
        let field = &doc.types().next().expect("a type").fields[0];
        NameGroups::read(field.dirs[0].arg("scopes"))
    }

    #[test]
    fn reads_groups_and_says_what_is_wrong() {
        let groups = |g: &[&[&str]]| {
            NameGroups::Groups(
                g.iter()
                    .map(|g| g.iter().map(|s| s.to_string()).collect())
                    .collect(),
            )
        };
        assert_eq!(
            read(r#"[["a", "b"], ["c"]]"#),
            groups(&[&["a", "b"], &["c"]])
        );
        assert_eq!(read("[]"), groups(&[]));
        assert_eq!(read(r#""a""#), NameGroups::NotList(r#""a""#.into()));
        assert_eq!(read(r#"["a"]"#), NameGroups::GroupNotList);
        assert_eq!(read("[[1]]"), NameGroups::NotString("1".into()));
    }
}
