use graphql_tools::parser::schema::{Directive, Value};

use super::directive_trait::FederationDirective;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JoinDirectiveDirective {
    pub graphs: Vec<String>,
    pub name: String,
    /// Serialized `args` from `@join__directive(..., args: { ... })` (connector metadata, etc.).
    pub args: Option<serde_json::Value>,
}

impl JoinDirectiveDirective {
    pub const NAME: &str = "join__directive";
}

#[derive(Clone, Copy)]
pub(crate) enum EnumLiterals {
    AsStrings,
    Reject,
}

pub(crate) fn graphql_value_to_json(
    value: &Value<'_, String>,
    enums: EnumLiterals,
) -> Result<serde_json::Value, String> {
    match value {
        Value::Variable(v) => Err(format!(
            "variables are not supported in join__directive values (got ${v})"
        )),
        Value::Int(n) => Ok(serde_json::Value::Number(serde_json::Number::from(
            n.as_i64().ok_or("int overflow")?,
        ))),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .ok_or_else(|| "invalid float for JSON".to_string()),
        Value::String(s) => Ok(serde_json::Value::String(s.clone())),
        Value::Boolean(b) => Ok(serde_json::Value::Bool(*b)),
        Value::Null => Ok(serde_json::Value::Null),
        Value::Enum(e) if matches!(enums, EnumLiterals::AsStrings) => {
            Ok(serde_json::Value::String(e.clone()))
        }
        Value::Enum(_) => Err("expected a string, not an enum literal".into()),
        Value::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(graphql_value_to_json(item, enums)?);
            }
            Ok(serde_json::Value::Array(out))
        }
        Value::Object(map) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in map {
                if obj
                    .insert(k.clone(), graphql_value_to_json(v, enums)?)
                    .is_some()
                {
                    return Err(format!("duplicate object field {k}"));
                }
            }
            Ok(serde_json::Value::Object(obj))
        }
    }
}

impl FederationDirective for JoinDirectiveDirective {
    fn sort_order(&self, other: &Self) -> std::cmp::Ordering {
        self.graphs
            .cmp(&other.graphs)
            .then(self.name.cmp(&other.name))
            .then_with(|| args_sort_key(&self.args).cmp(&args_sort_key(&other.args)))
    }

    fn directive_name() -> &'static str {
        Self::NAME
    }

    fn parse(directive: &Directive<'_, String>) -> Self
    where
        Self: Sized,
    {
        let mut result = Self::default();

        for (arg_name, arg_value) in &directive.arguments {
            match (arg_name.as_str(), arg_value) {
                ("graphs", Value::List(values)) => {
                    for value in values {
                        match value {
                            Value::String(graph_name) => {
                                result.graphs.push(graph_name.clone());
                            }
                            Value::Enum(graph_name) => {
                                result.graphs.push(graph_name.clone());
                            }
                            _ => {}
                        }
                    }
                }
                ("name", Value::String(name)) => {
                    result.name = name.to_owned();
                }
                ("name", Value::Enum(name)) => {
                    result.name = name.clone();
                }
                ("args", v) => {
                    result.args = match graphql_value_to_json(v, EnumLiterals::AsStrings) {
                        Ok(j) => Some(j),
                        Err(e) => {
                            tracing::warn!("failed to parse join__directive args as JSON: {e}");
                            None
                        }
                    };
                }
                _ => {}
            }
        }

        result
    }
}

fn args_sort_key(args: &Option<serde_json::Value>) -> String {
    args.as_ref().map(|v| v.to_string()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_fields_are_rejected_even_when_enums_are_allowed() {
        let args = Value::Object(vec![
            ("value".into(), Value::Enum("FIRST".into())),
            ("value".into(), Value::Enum("SECOND".into())),
        ]);
        assert_eq!(
            graphql_value_to_json(&args, EnumLiterals::AsStrings).unwrap_err(),
            "duplicate object field value"
        );
    }
}
