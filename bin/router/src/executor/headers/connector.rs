use http::{header, HeaderMap, HeaderName, HeaderValue};

use crate::{config::headers as config, vrl::expressions::ExecutableProgram};

use super::{
    compile::{
        build_header_name, build_header_value, materialize_match_spec, HeaderMatchSpecResult,
        HeaderRuleCompiler,
    },
    expression::vrl_value_to_header_value,
    plan::{RequestHeaderRule, RequestInsertExpression, RequestInsertStatic},
    request::RequestExpressionContext,
    sanitizer::is_denied_header,
};

pub(in crate::executor) struct ConnectorHeaderRule(Rule);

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
    ) -> Result<Self, &'static str> {
        let rule = match rule {
            config::RequestHeaderRule::Propagate(rule) => {
                let filter = materialize_match_spec(&rule.spec, None, None)
                    .map_err(|_| "invalid connector propagation match")?;
                let rename = rule
                    .rename
                    .as_deref()
                    .map(build_header_name)
                    .transpose()
                    .map_err(|_| "invalid connector propagation destination")?;
                if rename.as_ref().is_some_and(is_reserved_for_propagation) {
                    return Err("connector propagation destination is reserved");
                }
                let fallback = rule.default.as_ref().map(|value| {
                    let name = rename.as_ref().or_else(|| filter.single_name()).filter(|name| !is_reserved_for_propagation(name)).ok_or("connector propagation default needs a single named header or a rename")?;
                    let value = build_header_value(name.as_str(), value)
                        .map_err(|_| "invalid connector propagation default")?;
                    Ok::<_, &'static str>((name.clone(), value))
                }).transpose()?;
                Rule::Propagate {
                    filter,
                    rename,
                    fallback,
                }
            }
            config::RequestHeaderRule::Remove(rule) => {
                let filter = materialize_match_spec(&rule.spec, None, None)
                    .map_err(|_| "invalid connector removal match")?;
                Rule::Remove(filter)
            }
            config::RequestHeaderRule::Insert(config) => {
                let name = build_header_name(&config.name)
                    .map_err(|_| "invalid connector insertion destination")?;
                if is_transport_header(&name) {
                    return Err("connector insertion destination is reserved");
                }
                let mut actions = Vec::new();
                rule.compile(&mut actions)
                    .map_err(|_| "invalid connector header insertion")?;
                match actions.pop() {
                    Some(RequestHeaderRule::InsertStatic(rule)) => Rule::InsertStatic(rule),
                    Some(RequestHeaderRule::InsertExpression(rule)) => Rule::InsertExpression(rule),
                    _ => return Err("invalid connector header insertion"),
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

fn is_transport_header(name: &HeaderName) -> bool {
    is_denied_header(name) || *name == header::ACCEPT_ENCODING
}

fn is_reserved_for_propagation(name: &HeaderName) -> bool {
    is_transport_header(name) || *name == header::CONTENT_TYPE || *name == header::ACCEPT
}
