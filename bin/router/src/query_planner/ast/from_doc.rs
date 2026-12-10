//! The router's AST values read off a parsed document

use std::collections::BTreeMap;

use crate::query_planner::ast::value::Value;
use crate::query_planner::planner::doc::{self, Doc};

pub fn value(doc: &Doc<'_>, v: &doc::Value<'_>) -> Value {
    match v {
        doc::Value::Var(name) => Value::Variable(name.to_string()),
        doc::Value::Int(i) => Value::Int(*i),
        doc::Value::Float(f) => Value::Float(*f),
        doc::Value::Str(raw) => Value::String(doc.string(raw).to_string()),
        doc::Value::Bool(b) => Value::Boolean(*b),
        doc::Value::Null => Value::Null,
        doc::Value::Enum(e) => Value::Enum(e.to_string()),
        doc::Value::List(items) => Value::List(items.iter().map(|i| value(doc, i)).collect()),
        doc::Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(k, v)| (k.to_string(), value(doc, v)))
                .collect::<BTreeMap<_, _>>(),
        ),
    }
}
