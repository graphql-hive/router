use crate::executor::headers::{
    errors::HeaderRuleCompileError,
    plan::{
        HeaderAggregationStrategy, HeaderRulesPlan, RequestHeaderRule, RequestHeaderRules,
        RequestInsertExpression, RequestInsertStatic, RequestPropagateNamed, RequestPropagateRegex,
        RequestRemoveNamed, RequestRemoveRegex, ResponseHeaderRule, ResponseHeaderRules,
        ResponseInsertExpression, ResponseInsertStatic, ResponsePropagateNamed,
        ResponsePropagateRegex, ResponseRemoveNamed, ResponseRemoveRegex,
    },
};
use crate::vrl::expressions::CompileExpression;

use crate::config::headers as config;
use http::HeaderName;
use regex_automata::{meta, util::syntax::Config as SyntaxConfig};

pub trait HeaderRuleCompiler<A> {
    fn compile(&self, actions: &mut A) -> Result<(), HeaderRuleCompileError>;
}

impl HeaderRuleCompiler<Vec<RequestHeaderRule>> for config::RequestHeaderRule {
    fn compile(&self, actions: &mut Vec<RequestHeaderRule>) -> Result<(), HeaderRuleCompileError> {
        match self {
            config::RequestHeaderRule::Propagate(rule) => {
                let spec = materialize_match_spec(
                    &rule.spec,
                    rule.rename.as_ref(),
                    rule.default.as_ref(),
                )?;

                if !spec.header_names.is_empty() {
                    actions.push(RequestHeaderRule::PropagateNamed(RequestPropagateNamed {
                        names: spec.header_names,
                        default: spec.default_header_value,
                        rename: spec.rename_header,
                    }));
                }
                if spec.include_regex.is_some() {
                    actions.push(RequestHeaderRule::PropagateRegex(RequestPropagateRegex {
                        include: spec.include_regex,
                        exclude: spec.exclude_regex,
                    }));
                }
            }
            config::RequestHeaderRule::Insert(rule) => match &rule.source {
                config::InsertSource::Value { value } => {
                    actions.push(RequestHeaderRule::InsertStatic(RequestInsertStatic {
                        name: build_header_name(&rule.name)?,
                        value: build_header_value(&rule.name, value)?,
                    }));
                }
                config::InsertSource::Expression { expression } => {
                    let program = expression.compile_expression(None).map_err(|err| {
                        HeaderRuleCompileError::ExpressionBuild(rule.name.clone(), err.diagnostics)
                    })?;
                    actions.push(RequestHeaderRule::InsertExpression(
                        RequestInsertExpression {
                            name: build_header_name(&rule.name)?,
                            expression: Box::new(program),
                        },
                    ));
                }
            },
            config::RequestHeaderRule::Remove(rule) => {
                let spec = materialize_match_spec(&rule.spec, None, None)?;
                if !spec.header_names.is_empty() {
                    actions.push(RequestHeaderRule::RemoveNamed(RequestRemoveNamed {
                        names: spec.header_names,
                    }));
                }
                if let Some(regex_set) = spec.include_regex {
                    actions.push(RequestHeaderRule::RemoveRegex(RequestRemoveRegex {
                        regex: regex_set,
                    }));
                }
            }
        }

        Ok(())
    }
}

impl HeaderRuleCompiler<Vec<ResponseHeaderRule>> for config::ResponseHeaderRule {
    fn compile(&self, actions: &mut Vec<ResponseHeaderRule>) -> Result<(), HeaderRuleCompileError> {
        match self {
            config::ResponseHeaderRule::Propagate(rule) => {
                let aggregation_strategy = rule.algorithm.into();

                let spec = materialize_match_spec(
                    &rule.spec,
                    rule.rename.as_ref(),
                    rule.default.as_ref(),
                )?;

                validate_cache_control(&spec, rule.algorithm)?;

                if !spec.header_names.is_empty() {
                    actions.push(ResponseHeaderRule::PropagateNamed(ResponsePropagateNamed {
                        names: spec.header_names,
                        rename: spec.rename_header,
                        default: spec.default_header_value,
                        strategy: aggregation_strategy,
                    }));
                }

                if spec.include_regex.is_some() || spec.exclude_regex.is_some() {
                    actions.push(ResponseHeaderRule::PropagateRegex(ResponsePropagateRegex {
                        include: spec.include_regex,
                        exclude: spec.exclude_regex,
                        strategy: aggregation_strategy,
                    }));
                }
            }
            config::ResponseHeaderRule::Insert(rule) => {
                // an inserted value has to go through the merge like a subgraph's own, or it
                // replaces a `private` or `no-store`
                if build_header_name(&rule.name)? == http::header::CACHE_CONTROL
                    && !matches!(rule.algorithm, Some(config::AggregationAlgo::Append))
                {
                    return Err(HeaderRuleCompileError::CacheControlRequiresAppend);
                }

                let aggregation_strategy = rule.algorithm.into();
                match &rule.source {
                    config::InsertSource::Value { value } => {
                        actions.push(ResponseHeaderRule::InsertStatic(ResponseInsertStatic {
                            name: build_header_name(&rule.name)?,
                            value: build_header_value(&rule.name, value)?,
                            strategy: aggregation_strategy,
                        }));
                    }
                    config::InsertSource::Expression { expression } => {
                        // NOTE: In case we ever need to improve performance and not pass the whole context
                        // to VRL expressions, we can use:
                        // - compilation_result.program.info().target_assignments
                        // - compilation_result.program.info().target_queries
                        // to determine what parts of the context are actually needed by the expression
                        let program = expression.compile_expression(None).map_err(|err| {
                            HeaderRuleCompileError::ExpressionBuild(
                                rule.name.clone(),
                                err.diagnostics,
                            )
                        })?;
                        actions.push(ResponseHeaderRule::InsertExpression(
                            ResponseInsertExpression {
                                name: build_header_name(&rule.name)?,
                                expression: Box::new(program),
                                strategy: aggregation_strategy,
                            },
                        ));
                    }
                }
            }
            config::ResponseHeaderRule::Remove(rule) => {
                let spec = materialize_match_spec(&rule.spec, None, None)?;
                if !spec.header_names.is_empty() {
                    actions.push(ResponseHeaderRule::RemoveNamed(ResponseRemoveNamed {
                        names: spec.header_names,
                    }));
                }
                if let Some(regex_set) = spec.include_regex {
                    actions.push(ResponseHeaderRule::RemoveRegex(ResponseRemoveRegex {
                        regex: regex_set,
                    }));
                }
            }
        }

        Ok(())
    }
}

pub fn compile_headers_plan(
    cfg: &config::HeadersConfig,
) -> Result<HeaderRulesPlan, HeaderRuleCompileError> {
    let mut request_plan = RequestHeaderRules::default();
    let mut response_plan = ResponseHeaderRules::default();

    if let Some(global_rules) = &cfg.all {
        request_plan.global = compile_request_header_rules(global_rules)?;
        response_plan.global = compile_response_header_rules(global_rules)?;
    }

    if let Some(subgraph_rules_map) = &cfg.subgraphs {
        for (subgraph_name, subgraph_rules) in subgraph_rules_map {
            let request_actions = compile_request_header_rules(subgraph_rules)?;
            let response_actions = compile_response_header_rules(subgraph_rules)?;
            request_plan
                .by_subgraph
                .insert(subgraph_name.clone(), request_actions);
            response_plan
                .by_subgraph
                .insert(subgraph_name.clone(), response_actions);
        }
    }

    Ok(HeaderRulesPlan {
        request: request_plan,
        response: response_plan,
    })
}

fn compile_request_header_rules(
    header_rules: &config::HeaderRules,
) -> Result<Vec<RequestHeaderRule>, HeaderRuleCompileError> {
    let mut request_actions = Vec::new();
    if let Some(request_rule_entries) = &header_rules.request {
        for request_rule in request_rule_entries {
            request_rule.compile(&mut request_actions)?;
        }
    }
    Ok(request_actions)
}

fn compile_response_header_rules(
    header_rules: &config::HeaderRules,
) -> Result<Vec<ResponseHeaderRule>, HeaderRuleCompileError> {
    let mut response_actions = Vec::new();
    if let Some(response_rule_entries) = &header_rules.response {
        for response_rule in response_rule_entries {
            response_rule.compile(&mut response_actions)?;
        }
    }
    Ok(response_actions)
}

struct HeaderMatchSpecResult {
    header_names: Vec<HeaderName>,
    include_regex: Option<meta::Regex>,
    exclude_regex: Option<meta::Regex>,
    rename_header: Option<HeaderName>,
    default_header_value: Option<http::HeaderValue>,
}

fn validate_cache_control(
    spec: &HeaderMatchSpecResult,
    algorithm: config::AggregationAlgo,
) -> Result<(), HeaderRuleCompileError> {
    // named path has no exclude at runtime, so exclude can only
    // negate a regex match, never a named match
    let named_includes = spec
        .header_names
        .iter()
        .any(|n| n.as_str() == "cache-control");
    // only a named match can be renamed, a regex one keeps its name
    let renames_to = spec
        .rename_header
        .as_ref()
        .is_some_and(|n| n.as_str() == "cache-control");
    let regex_includes = spec
        .include_regex
        .as_ref()
        .is_some_and(|re| re.is_match("cache-control"));
    let regex_excludes = spec
        .exclude_regex
        .as_ref()
        .is_some_and(|re| re.is_match("cache-control"));
    let will_propagate = named_includes || renames_to || (regex_includes && !regex_excludes);
    if !matches!(algorithm, config::AggregationAlgo::Append) && will_propagate {
        return Err(HeaderRuleCompileError::CacheControlRequiresAppend);
    }
    Ok(())
}

fn materialize_match_spec(
    match_spec: &config::MatchSpec,
    rename_to: Option<&String>,
    default_value: Option<&String>,
) -> Result<HeaderMatchSpecResult, HeaderRuleCompileError> {
    let header_names = match &match_spec.named {
        Some(config::OneOrMany::One(single_name)) => vec![build_header_name(single_name)?],
        Some(config::OneOrMany::Many(many_names)) => many_names
            .iter()
            .map(|name| build_header_name(name))
            .collect::<Result<Vec<_>, _>>()?,
        None => Vec::new(),
    };

    let include_regex = match match_spec.matching.as_ref() {
        None => None,
        Some(config::OneOrMany::One(pattern)) => build_regex_many(std::slice::from_ref(pattern))?,
        Some(config::OneOrMany::Many(pattern_vec)) => build_regex_many(pattern_vec)?,
    };

    let exclude_regex = match match_spec.exclude.as_deref() {
        None => None,
        Some(pattern_vec) => build_regex_many(pattern_vec)?,
    };

    let rename_header = rename_to
        .map(|name| match header_names.len() == 1 {
            true => build_header_name(name),
            false => Err(HeaderRuleCompileError::InvalidRename),
        })
        .transpose()?;

    let default_header_value = default_value
        .map(|value| match header_names.len() == 1 {
            true => build_header_value(header_names[0].as_str(), value),
            false => Err(HeaderRuleCompileError::InvalidDefault),
        })
        .transpose()?;

    Ok(HeaderMatchSpecResult {
        header_names,
        include_regex,
        exclude_regex,
        rename_header,
        default_header_value,
    })
}

fn build_header_name(header_name_str: &str) -> Result<http::HeaderName, HeaderRuleCompileError> {
    http::HeaderName::from_bytes(header_name_str.as_bytes())
        .map_err(|err| HeaderRuleCompileError::BadHeaderName(header_name_str.into(), err))
}

fn build_header_value(
    header_name_str: &str,
    header_value_str: &str,
) -> Result<http::HeaderValue, HeaderRuleCompileError> {
    http::HeaderValue::from_str(header_value_str)
        .map_err(|err| HeaderRuleCompileError::BadHeaderValue(header_name_str.to_string(), err))
}

fn build_regex_many(patterns: &[String]) -> Result<Option<meta::Regex>, HeaderRuleCompileError> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut regex_builder = meta::Regex::builder();
    regex_builder.syntax(SyntaxConfig::new().unicode(false).utf8(false));
    regex_builder
        .build_many(patterns)
        .map(Some)
        .map_err(|e| Box::new(e).into())
}

impl From<config::AggregationAlgo> for HeaderAggregationStrategy {
    fn from(algo: config::AggregationAlgo) -> Self {
        match algo {
            config::AggregationAlgo::First => HeaderAggregationStrategy::First,
            config::AggregationAlgo::Last => HeaderAggregationStrategy::Last,
            config::AggregationAlgo::Append => HeaderAggregationStrategy::Append,
        }
    }
}

impl From<Option<config::AggregationAlgo>> for HeaderAggregationStrategy {
    fn from(algo: Option<config::AggregationAlgo>) -> Self {
        match algo {
            Some(config::AggregationAlgo::First) => HeaderAggregationStrategy::First,
            Some(config::AggregationAlgo::Last) => HeaderAggregationStrategy::Last,
            Some(config::AggregationAlgo::Append) => HeaderAggregationStrategy::Append,
            None => HeaderAggregationStrategy::Last,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::headers as config;
    use http::HeaderName;

    use crate::executor::headers::{
        compile::{build_header_value, HeaderRuleCompiler},
        errors::HeaderRuleCompileError,
        plan::{HeaderAggregationStrategy, RequestHeaderRule, ResponseHeaderRule},
    };

    fn header_name_owned(s: &str) -> HeaderName {
        HeaderName::from_bytes(s.as_bytes()).unwrap()
    }

    #[test]
    fn test_propagate_named_request() {
        let rule = config::RequestHeaderRule::Propagate(config::RequestPropagateRule {
            spec: config::MatchSpec {
                named: Some(config::OneOrMany::One("x-test".to_string())),
                matching: None,
                exclude: None,
            },
            rename: None,
            default: None,
        });
        let mut actions = Vec::new();
        rule.compile(&mut actions).unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            RequestHeaderRule::PropagateNamed(data) => {
                assert_eq!(data.names, vec![header_name_owned("x-test")]);
                assert!(data.default.is_none());
                assert!(data.rename.is_none());
            }
            _ => panic!("Expected PropagateNamed"),
        }
    }

    #[test]
    fn test_set_request() {
        let rule = config::RequestHeaderRule::Insert(config::RequestInsertRule {
            name: "x-set".to_string(),
            source: config::InsertSource::Value {
                value: "abc".to_string(),
            },
        });
        let mut actions = Vec::new();
        rule.compile(&mut actions).unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            RequestHeaderRule::InsertStatic(data) => {
                assert_eq!(data.name, header_name_owned("x-set"));
                assert_eq!(data.value, build_header_value("x-set", "abc").unwrap());
            }
            _ => panic!("Expected SetStatic"),
        }
    }

    #[test]
    fn test_remove_named_request() {
        let rule = config::RequestHeaderRule::Remove(config::RemoveRule {
            spec: config::MatchSpec {
                named: Some(config::OneOrMany::One("x-remove".to_string())),
                matching: None,
                exclude: None,
            },
        });
        let mut actions = Vec::new();
        rule.compile(&mut actions).unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            RequestHeaderRule::RemoveNamed(data) => {
                assert_eq!(data.names, vec![header_name_owned("x-remove")]);
            }
            _ => panic!("Expected RemoveNamed"),
        }
    }

    #[test]
    fn test_invalid_default_request() {
        let rule = config::RequestHeaderRule::Propagate(config::RequestPropagateRule {
            spec: config::MatchSpec {
                named: Some(config::OneOrMany::Many(vec![
                    "x1".to_string(),
                    "x2".to_string(),
                ])),
                matching: None,
                exclude: None,
            },
            rename: None,
            default: Some("def".to_string()),
        });
        let mut actions = Vec::new();
        let err = rule.compile(&mut actions).unwrap_err();
        match err {
            HeaderRuleCompileError::InvalidDefault => {}
            _ => panic!("Expected InvalidDefault error"),
        }
    }

    #[test]
    fn test_propagate_named_response() {
        let rule = config::ResponseHeaderRule::Propagate(config::ResponsePropagateRule {
            spec: config::MatchSpec {
                named: Some(config::OneOrMany::One("x-resp".to_string())),
                matching: None,
                exclude: None,
            },
            rename: None,
            default: None,
            algorithm: config::AggregationAlgo::First,
        });
        let mut actions = Vec::new();
        rule.compile(&mut actions).unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            ResponseHeaderRule::PropagateNamed(data) => {
                assert_eq!(data.names, vec![header_name_owned("x-resp")]);
                assert!(matches!(data.strategy, HeaderAggregationStrategy::First));
            }
            _ => panic!("Expected PropagateNamed"),
        }
    }

    #[test]
    fn test_cache_control_propagate_first_is_compile_error() {
        for algo in [
            config::AggregationAlgo::First,
            config::AggregationAlgo::Last,
        ] {
            let rule = config::ResponseHeaderRule::Propagate(config::ResponsePropagateRule {
                spec: config::MatchSpec {
                    named: Some(config::OneOrMany::One("cache-control".to_string())),
                    matching: None,
                    exclude: None,
                },
                rename: None,
                default: None,
                algorithm: algo,
            });
            let mut actions = Vec::new();
            let err = rule.compile(&mut actions).unwrap_err();
            assert!(
                matches!(err, HeaderRuleCompileError::CacheControlRequiresAppend),
                "expected CacheControlRequiresAppend for {algo:?}"
            );
        }
    }

    #[test]
    fn test_cache_control_matching_regex_is_compile_error() {
        for pattern in ["cache-control", "cache.*", "^cache-control$", ".*"] {
            for algo in [
                config::AggregationAlgo::First,
                config::AggregationAlgo::Last,
            ] {
                let rule = config::ResponseHeaderRule::Propagate(config::ResponsePropagateRule {
                    spec: config::MatchSpec {
                        named: None,
                        matching: Some(config::OneOrMany::One(pattern.to_string())),
                        exclude: None,
                    },
                    rename: None,
                    default: None,
                    algorithm: algo,
                });
                let mut actions = Vec::new();
                let err = rule.compile(&mut actions).unwrap_err();
                assert!(
                    matches!(err, HeaderRuleCompileError::CacheControlRequiresAppend),
                    "expected CacheControlRequiresAppend for pattern={pattern:?} algo={algo:?}"
                );
            }
        }
    }

    #[test]
    fn test_cache_control_named_with_exclude_is_still_compile_error() {
        // exclude only applies to the regex path at runtime, so it must not
        // suppress the error for a named: cache-control rule
        for algo in [
            config::AggregationAlgo::First,
            config::AggregationAlgo::Last,
        ] {
            let rule = config::ResponseHeaderRule::Propagate(config::ResponsePropagateRule {
                spec: config::MatchSpec {
                    named: Some(config::OneOrMany::One("cache-control".to_string())),
                    matching: None,
                    exclude: Some(vec!["cache-control".to_string()]),
                },
                rename: None,
                default: None,
                algorithm: algo,
            });
            let mut actions = Vec::new();
            let err = rule.compile(&mut actions).unwrap_err();
            assert!(
                matches!(err, HeaderRuleCompileError::CacheControlRequiresAppend),
                "expected CacheControlRequiresAppend for {algo:?}"
            );
        }
    }

    #[test]
    fn test_cache_control_matching_excluded_is_ok() {
        // matching catches cache-control but exclude removes it - no error
        for algo in [
            config::AggregationAlgo::First,
            config::AggregationAlgo::Last,
        ] {
            let rule = config::ResponseHeaderRule::Propagate(config::ResponsePropagateRule {
                spec: config::MatchSpec {
                    named: None,
                    matching: Some(config::OneOrMany::One(".*".to_string())),
                    exclude: Some(vec!["cache-control".to_string()]),
                },
                rename: None,
                default: None,
                algorithm: algo,
            });
            let mut actions = Vec::new();
            rule.compile(&mut actions)
                .unwrap_or_else(|e| panic!("unexpected error for algo={algo:?}: {e}"));
        }
    }

    #[test]
    fn test_cache_control_in_many_named_is_compile_error() {
        for algo in [
            config::AggregationAlgo::First,
            config::AggregationAlgo::Last,
        ] {
            let rule = config::ResponseHeaderRule::Propagate(config::ResponsePropagateRule {
                spec: config::MatchSpec {
                    named: Some(config::OneOrMany::Many(vec![
                        "x-custom".to_string(),
                        "Cache-Control".to_string(),
                    ])),
                    matching: None,
                    exclude: None,
                },
                rename: None,
                default: None,
                algorithm: algo,
            });
            let mut actions = Vec::new();
            let err = rule.compile(&mut actions).unwrap_err();
            assert!(
                matches!(err, HeaderRuleCompileError::CacheControlRequiresAppend),
                "expected CacheControlRequiresAppend for {algo:?}"
            );
        }
    }

    #[test]
    fn test_cache_control_rename_destination_requires_append() {
        let compile = |algorithm| {
            let rule = config::ResponseHeaderRule::Propagate(config::ResponsePropagateRule {
                spec: config::MatchSpec {
                    named: Some(config::OneOrMany::One("x-policy".to_string())),
                    matching: None,
                    exclude: None,
                },
                rename: Some("Cache-Control".to_string()),
                default: None,
                algorithm,
            });
            rule.compile(&mut Vec::new())
        };
        for algo in [
            config::AggregationAlgo::First,
            config::AggregationAlgo::Last,
        ] {
            assert!(
                matches!(
                    compile(algo),
                    Err(HeaderRuleCompileError::CacheControlRequiresAppend)
                ),
                "expected CacheControlRequiresAppend for {algo:?}"
            );
        }
        compile(config::AggregationAlgo::Append).unwrap();
    }

    #[test]
    fn test_cache_control_insert_requires_append() {
        let compile = |source: config::InsertSource, algorithm| {
            let rule = config::ResponseHeaderRule::Insert(config::ResponseInsertRule {
                name: "Cache-Control".to_string(),
                source,
                algorithm,
            });
            rule.compile(&mut Vec::new())
        };
        for source in [
            config::InsertSource::Value {
                value: "public, max-age=60".to_string(),
            },
            config::InsertSource::Expression {
                expression: r#""public, max-age=60""#.to_string(),
            },
        ] {
            for algorithm in [
                None,
                Some(config::AggregationAlgo::First),
                Some(config::AggregationAlgo::Last),
            ] {
                let err = compile(source.clone(), algorithm).expect_err(&format!(
                    "expected an error for {source:?} with {algorithm:?}"
                ));
                assert!(matches!(
                    err,
                    HeaderRuleCompileError::CacheControlRequiresAppend
                ));
                assert!(
                    err.to_string().contains("defaults to 'last'"),
                    "the message must say an insert without algorithm is refused: {err}"
                );
            }
            compile(source, Some(config::AggregationAlgo::Append)).unwrap();
        }
    }

    #[test]
    fn test_cache_control_propagate_append_is_ok() {
        for name in ["Cache-Control", "cache-control", "CACHE-CONTROL"] {
            let rule = config::ResponseHeaderRule::Propagate(config::ResponsePropagateRule {
                spec: config::MatchSpec {
                    named: Some(config::OneOrMany::One(name.to_string())),
                    matching: None,
                    exclude: None,
                },
                rename: None,
                default: None,
                algorithm: config::AggregationAlgo::Append,
            });
            let mut actions = Vec::new();
            rule.compile(&mut actions)
                .unwrap_or_else(|e| panic!("unexpected error for {name}: {e}"));
            assert_eq!(actions.len(), 1);
        }
    }
}
