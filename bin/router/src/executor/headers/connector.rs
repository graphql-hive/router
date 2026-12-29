use http::{HeaderMap, HeaderName, HeaderValue};

use crate::{config::headers as config, vrl::expressions::ExecutableProgram};

use super::{
    compile::{
        build_header_name, build_header_value, materialize_match_spec, HeaderMatchSpecResult,
        HeaderRuleCompiler,
    },
    errors::HeaderRuleCompileError,
    expression::vrl_value_to_header_value,
    plan::{RequestHeaderRule, RequestInsertExpression, RequestInsertStatic},
    request::RequestExpressionContext,
};

pub(in crate::executor) struct ConnectorHeaderRule(Rule);

#[derive(Debug, thiserror::Error)]
pub(in crate::executor) enum ConnectorHeaderError {
    #[error(transparent)]
    Rule(#[from] HeaderRuleCompileError),
    #[error("connector propagation destination is reserved")]
    PropagationDestinationReserved,
    #[error("connector insertion destination is reserved")]
    InsertionDestinationReserved,
    #[error("connector propagation default needs a single named header or a rename")]
    InvalidDefault,
    #[error("invalid connector header insertion")]
    InvalidInsertion,
}

enum Rule {
    Propagate {
        filter: HeaderMatchSpecResult,
        rename: Option<HeaderName>,
        fallback: Option<(HeaderName, HeaderValue)>,
    },
    Remove(HeaderMatchSpecResult),
    InsertStatic(RequestInsertStatic),
    InsertExpression(RequestInsertExpression),
}

impl ConnectorHeaderRule {
    pub(in crate::executor) fn compile(
        rule: &config::RequestHeaderRule,
    ) -> Result<Self, ConnectorHeaderError> {
        let rule = match rule {
            config::RequestHeaderRule::Propagate(rule) => {
                let filter = materialize_match_spec(&rule.spec, None, None)?;
                let rename = rule.rename.as_deref().map(build_header_name).transpose()?;
                if rename.as_ref().is_some_and(is_reserved_for_propagation) {
                    return Err(ConnectorHeaderError::PropagationDestinationReserved);
                }
                let fallback = rule
                    .default
                    .as_ref()
                    .map(|value| {
                        let name = rename
                            .as_ref()
                            .or_else(|| filter.single_name())
                            .filter(|name| !is_reserved_for_propagation(name))
                            .ok_or(ConnectorHeaderError::InvalidDefault)?;
                        let value = build_header_value(name.as_str(), value)?;
                        Ok::<_, ConnectorHeaderError>((name.clone(), value))
                    })
                    .transpose()?;
                Rule::Propagate {
                    filter,
                    rename,
                    fallback,
                }
            }
            config::RequestHeaderRule::Remove(rule) => {
                Rule::Remove(materialize_match_spec(&rule.spec, None, None)?)
            }
            config::RequestHeaderRule::Insert(config) => {
                let name = build_header_name(&config.name)?;
                if is_transport_header(&name) {
                    return Err(ConnectorHeaderError::InsertionDestinationReserved);
                }
                let mut actions = Vec::new();
                rule.compile(&mut actions)?;
                match actions.pop() {
                    Some(RequestHeaderRule::InsertStatic(rule)) => Rule::InsertStatic(rule),
                    Some(RequestHeaderRule::InsertExpression(rule)) => Rule::InsertExpression(rule),
                    _ => return Err(ConnectorHeaderError::InvalidInsertion),
                }
            }
        };
        Ok(Self(rule))
    }

    pub(in crate::executor) fn apply(
        &self,
        context: &RequestExpressionContext<'_>,
        headers: &mut HeaderMap,
    ) -> Result<(), &'static str> {
        match &self.0 {
            Rule::Propagate {
                filter,
                rename,
                fallback,
            } => {
                let incoming = &context.client_request.headers;
                let mut matched = false;
                for name in incoming.keys() {
                    if is_reserved_for_propagation(name) || !filter.matches(name) {
                        continue;
                    }
                    let destination = rename.as_ref().unwrap_or(name);
                    if !matched || rename.is_none() {
                        headers.remove(destination);
                    }
                    for value in incoming.get_all(name) {
                        headers.append(destination, value.into());
                    }
                    matched = true;
                }
                if !matched {
                    if let Some((name, value)) = fallback {
                        headers.insert(name, value.clone());
                    }
                }
            }
            Rule::Remove(filter) => {
                let remove: Vec<_> = headers
                    .keys()
                    .filter(|name| !is_transport_header(name) && filter.matches(name))
                    .cloned()
                    .collect();
                for name in remove {
                    headers.remove(name);
                }
            }
            Rule::InsertStatic(rule) => {
                headers.insert(&rule.name, rule.value.clone());
            }
            Rule::InsertExpression(rule) => {
                let result = rule
                    .expression
                    .execute(context.into())
                    .map_err(|_| "connector header expression failed")?;
                if let Some(value) = vrl_value_to_header_value(result) {
                    headers.insert(&rule.name, value);
                }
            }
        }
        Ok(())
    }
}

/// Router header rules cannot insert, remove or propagate headers managed by the HTTP client.
/// Only a connector declaration may override `Host` with a `value` template.
fn is_transport_header(name: &HeaderName) -> bool {
    hive_federation_composition::connectors::is_transport_header(name)
        || *name == http::header::HOST
}

fn is_reserved_for_propagation(name: &HeaderName) -> bool {
    is_transport_header(name) || hive_federation_composition::connectors::is_static_header(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connector_propagation_error_includes_invalid_regex_and_cause() {
        let pattern = "^x-broken[";
        let rule = config::RequestHeaderRule::Propagate(config::RequestPropagateRule {
            spec: config::MatchSpec {
                matching: Some(config::OneOrMany::One(pattern.into())),
                ..Default::default()
            },
            ..Default::default()
        });

        let Err(err) = ConnectorHeaderRule::compile(&rule) else {
            panic!("malformed regex unexpectedly compiled");
        };
        let message = err.to_string();
        assert!(message.contains(pattern), "{message}");
        assert!(message.contains("unclosed character class"), "{message}");
    }
}
