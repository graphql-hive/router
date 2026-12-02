use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use super::{Coalesce, Expr, Head, Member, Method, Selection, Step};

/// Values supplied by the caller for named Connector variables, without their `$` prefix.
pub type Variables = HashMap<String, Value>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProblemKind {
    Mapping,
    Error,
    Warning,
}

/// A diagnostic produced during mapping, separate from the mapped value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Problem {
    pub kind: ProblemKind,
    pub message: String,
    pub input_path: Vec<Value>,
    pub output_path: Vec<Value>,
}

impl Selection {
    /// Evaluates this selection. Missing output is `None`, distinct from JSON null.
    pub fn apply(&self, input: &Value, variables: &Variables) -> (Option<Value>, Vec<Problem>) {
        let mut eval = Eval {
            variables,
            locals: Vec::new(),
            problems: Vec::new(),
        };
        let value = eval.expr(&self.0, Scope::root(input));
        let mut seen = HashSet::new();
        eval.problems.retain(|problem| seen.insert(problem.clone()));
        (value, eval.problems)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    pub(super) at: &'a Value,
    pub(super) input_path: &'a [Value],
    dollar: &'a Value,
    dollar_path: &'a [Value],
}

impl<'a> Scope<'a> {
    fn root(input: &'a Value) -> Self {
        Self {
            at: input,
            dollar: input,
            input_path: &[],
            dollar_path: &[],
        }
    }

    pub(super) fn at(self, at: &'a Value, input_path: &'a [Value]) -> Self {
        Self {
            at,
            input_path,
            ..self
        }
    }
}

pub(super) struct Eval<'a> {
    variables: &'a Variables,
    pub(super) locals: Vec<(String, Value)>,
    pub(super) problems: Vec<Problem>,
}

impl Eval<'_> {
    pub(super) fn problem(
        &mut self,
        kind: ProblemKind,
        message: impl Into<String>,
        input_path: &[Value],
    ) {
        self.problems.push(Problem {
            kind,
            message: message.into(),
            input_path: input_path.to_vec(),
            output_path: Vec::new(),
        });
    }

    pub(super) fn prepend_output(&mut self, start: usize, segment: impl Into<Value>) {
        let segment = segment.into();
        for problem in &mut self.problems[start..] {
            problem.output_path.insert(0, segment.clone());
        }
    }

    pub(super) fn expr(&mut self, expr: &Expr, scope: Scope<'_>) -> Option<Value> {
        match expr {
            Expr::Literal(value) => Some(value.clone()),
            Expr::Array(items) => Some(Value::Array(
                items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| {
                        let start = self.problems.len();
                        let value = self.expr(item, scope).unwrap_or(Value::Null);
                        self.prepend_output(start, i);
                        value
                    })
                    .collect(),
            )),
            Expr::Fields(fields) => Some(self.selection(fields, scope)),
            Expr::Object(fields) => Some(self.object(fields, scope)),
            Expr::LegacyObject(fields) => Some(Value::Object(
                fields
                    .iter()
                    .filter_map(|member| {
                        Some((
                            member.name.clone().unwrap(),
                            self.expr(&member.value, scope)?,
                        ))
                    })
                    .collect(),
            )),
            Expr::Coalesce(operator, operands) => {
                let start = self.problems.len();
                let mut result = None;
                for (i, operand) in operands.iter().enumerate() {
                    let before = self.problems.len();
                    result = self.expr(operand, scope);
                    if result.as_ref().is_some_and(|v| {
                        !v.is_null() || *operator == Coalesce::Missing || i + 1 == operands.len()
                    }) {
                        let successful = self.problems.split_off(before);
                        let earlier = self.problems.split_off(start);
                        self.problems.extend(
                            earlier
                                .into_iter()
                                .filter(|p| p.kind != ProblemKind::Mapping),
                        );
                        self.problems.extend(successful);
                        break;
                    }
                }
                result
            }
            Expr::Path(head, steps, fields) => self.path(head, steps, fields.as_deref(), scope),
        }
    }

    fn path(
        &mut self,
        head: &Head,
        steps: &[Step],
        fields: Option<&[Member]>,
        scope: Scope<'_>,
    ) -> Option<Value> {
        let mut path = scope.input_path.to_vec();
        let mut value = match head {
            Head::Dollar => {
                path = scope.dollar_path.to_vec();
                scope.dollar.clone()
            }
            Head::At => scope.at.clone(),
            Head::Key(key) => {
                path = scope.dollar_path.to_vec();
                self.key(
                    scope.dollar,
                    key,
                    &mut path,
                    matches!(steps.first(), Some(Step::Optional)),
                )?
            }
            Head::Variable(name) => {
                let value = self
                    .locals
                    .iter()
                    .rev()
                    .find(|(var, _)| var == name)
                    .map(|(_, value)| value)
                    .or_else(|| self.variables.get(name));
                if let Some(value) = value {
                    path = vec![Value::from(format!("${name}"))];
                    value.clone()
                } else {
                    self.problem(
                        ProblemKind::Mapping,
                        format!("variable ${name} not found"),
                        &path,
                    );
                    return None;
                }
            }
            Head::Expression(expr) | Head::Literal(expr) => self.expr(expr, scope)?,
        };
        let locals_start = self.locals.len();
        let result = (|| {
            for (index, step) in steps.iter().enumerate() {
                match step {
                    Step::Key(key) => {
                        value = self.key(
                            &value,
                            key,
                            &mut path,
                            matches!(steps.get(index + 1), Some(Step::Optional)),
                        )?;
                    }
                    Step::Optional if value.is_null() => return None,
                    Step::Optional => {}
                    Step::Method(method, args) => {
                        path.push(Value::from(format!("->{}", method.name())));
                        value = self.method(*method, args, scope.at(&value, &path))?;
                    }
                }
            }
            if let Some(fields) = fields {
                value = self.selection(fields, scope.at(&value, &path));
            }
            Some(value)
        })();
        self.locals.truncate(locals_start);
        result
    }

    fn key(
        &mut self,
        input: &Value,
        key: &str,
        path: &mut Vec<Value>,
        optional: bool,
    ) -> Option<Value> {
        let result = match input {
            Value::Array(values) => Some(Value::Array(
                values
                    .iter()
                    .enumerate()
                    .map(|(i, value)| {
                        path.push(Value::from(i));
                        let start = self.problems.len();
                        let output = self.key(value, key, path, false).unwrap_or(Value::Null);
                        self.prepend_output(start, i);
                        path.truncate(path.len() - 2);
                        output
                    })
                    .collect(),
            )),
            _ => input.get(key).cloned(),
        };
        path.push(Value::from(key));
        if result.is_none() && (!optional || !input.is_object()) {
            self.problem(
                ProblemKind::Mapping,
                format!("property '{key}' not found"),
                path,
            );
        }
        result
    }

    fn selection(&mut self, fields: &[Member], scope: Scope<'_>) -> Value {
        if let Value::Array(values) = scope.at {
            return Value::Array(
                values
                    .iter()
                    .enumerate()
                    .map(|(i, value)| {
                        let path = [scope.input_path, &[Value::from(i)]].concat();
                        let start = self.problems.len();
                        let output = self.selection(fields, scope.at(value, &path));
                        self.prepend_output(start, i);
                        output
                    })
                    .collect(),
            );
        }
        let output = self.object(
            fields,
            Scope {
                dollar: scope.at,
                dollar_path: scope.input_path,
                ..scope
            },
        );
        if !scope.at.is_object() && output.as_object().is_some_and(Map::is_empty) {
            return scope.at.clone();
        }
        output
    }

    fn object(&mut self, fields: &[Member], scope: Scope<'_>) -> Value {
        let mut result = Value::Object(Map::new());
        for member in fields {
            let start = self.problems.len();
            let value = self.expr(&member.value, scope);
            let value = if let Some(name) = &member.name {
                self.prepend_output(start, name.as_str());
                value.map(|value| Value::Object(Map::from_iter([(name.clone(), value)])))
            } else if member.explicit_spread || matches!(&member.value, Expr::Path(_, _, Some(_))) {
                match value {
                    Some(Value::Object(_) | Value::Null) => value,
                    Some(_) => {
                        self.problem(
                            ProblemKind::Mapping,
                            "spread requires an object or null",
                            scope.input_path,
                        );
                        None
                    }
                    None => {
                        self.problem(
                            ProblemKind::Mapping,
                            "spread produced no value",
                            scope.input_path,
                        );
                        None
                    }
                }
            } else {
                value
            };
            if let Some(value) = value {
                self.merge(&mut result, value, scope.input_path);
            }
        }
        result
    }

    fn merge(&mut self, target: &mut Value, source: Value, path: &[Value]) {
        match (target, source) {
            (Value::Object(target), Value::Object(source)) => {
                for (key, value) in source {
                    match target.entry(key) {
                        serde_json::map::Entry::Vacant(entry) => {
                            entry.insert(value);
                        }
                        serde_json::map::Entry::Occupied(mut entry) => {
                            self.merge(entry.get_mut(), value, path)
                        }
                    }
                }
            }
            (Value::Array(target), Value::Array(source)) => {
                for (i, value) in source.into_iter().enumerate() {
                    if let Some(slot) = target.get_mut(i) {
                        self.merge(slot, value, path);
                    } else {
                        target.push(value);
                    }
                }
            }
            (Value::Null, _) => {}
            (target, Value::Null) => *target = Value::Null,
            (target, source) => {
                if std::mem::discriminant(target) != std::mem::discriminant(&source) {
                    self.problem(
                        ProblemKind::Mapping,
                        "lossy merge between different JSON types",
                        path,
                    );
                }
                *target = source;
            }
        }
    }

    fn method(&mut self, method: Method, _args: &[Expr], scope: Scope<'_>) -> Option<Value> {
        self.problem(
            ProblemKind::Mapping,
            format!("method ->{} is not implemented", method.name()),
            scope.input_path,
        );
        None
    }
}
