use std::borrow::Cow;
use std::collections::HashMap;
use std::rc::Rc;

use serde_json::{map::Entry, Map, Value};

use super::{Coalesce, Expr, Head, Member, Selection, Step};

/// Values supplied by the caller for named Connector variables, without their `$` prefix.
/// Evaluation never accesses the environment or request data directly.
#[derive(Clone, Default)]
pub struct Variables<'a>(HashMap<String, Cow<'a, Value>>);

impl<'a> Variables<'a> {
    /// Binds a variable to an owned JSON value, replacing any previous binding.
    pub fn insert(&mut self, name: String, value: Value) {
        self.0.insert(name, Cow::Owned(value));
    }

    /// Binds a variable without copying its value, replacing any previous binding.
    pub fn insert_borrowed(&mut self, name: String, value: &'a Value) {
        self.0.insert(name, Cow::Borrowed(value));
    }

    fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name).map(Cow::as_ref)
    }
}

impl<const N: usize> From<[(String, Value); N]> for Variables<'_> {
    fn from(values: [(String, Value); N]) -> Self {
        Self(HashMap::from(
            values.map(|(name, value)| (name, Cow::Owned(value))),
        ))
    }
}

impl Selection {
    /// Evaluates this selection. Missing output is `None`, distinct from JSON null. Adds the
    /// number of mapping problems hit along the way to `problems`. Exhausting the evaluation
    /// budget for materialized JSON values counts as a problem and returns an error.
    pub fn apply(
        &self,
        input: &Value,
        variables: &Variables<'_>,
        problems: &mut usize,
    ) -> Result<Option<Value>, &'static str> {
        let mut eval = Eval {
            variables,
            locals: Vec::new(),
            remaining: 64 * 1024 * 1024,
            array_depth: 0,
            problems: 0,
        };
        let value = eval.expr(&self.0, Scope::root(input));
        *problems += eval.problems;
        if eval.remaining == 0 {
            *problems += 1;
            return Err("Connector mapping evaluation limit exceeded");
        }
        Ok(value)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    pub(super) at: &'a Value,
    dollar: &'a Value,
}

impl<'a> Scope<'a> {
    fn root(input: &'a Value) -> Self {
        Self {
            at: input,
            dollar: input,
        }
    }

    pub(super) fn at(self, at: &'a Value) -> Self {
        Self { at, ..self }
    }
}

pub(super) struct Eval<'a> {
    variables: &'a Variables<'a>,
    locals: Vec<(String, Rc<Value>)>,
    remaining: usize,
    array_depth: usize,
    pub(super) problems: usize,
}

// charge materialized values, including repeated copies of a local and stringified json
fn charge(value: &Value, remaining: &mut usize, depth: usize) -> bool {
    *remaining = remaining.saturating_sub(128);
    if depth > 128 || *remaining == 0 {
        *remaining = 0;
        return false;
    }
    match value {
        Value::Array(items) => items.iter().all(|item| charge(item, remaining, depth + 1)),
        Value::Object(fields) => fields.iter().all(|(key, item)| {
            *remaining = remaining.saturating_sub(key.len());
            charge(item, remaining, depth + 1)
        }),
        Value::String(s) => {
            *remaining = remaining.saturating_sub(s.len());
            *remaining > 0
        }
        _ => true,
    }
}

impl Eval<'_> {
    pub(super) fn bind_local(&mut self, name: String, value: Value) {
        self.locals.push((name, Rc::new(value)));
    }

    pub(super) fn expr(&mut self, expr: &Expr, scope: Scope<'_>) -> Option<Value> {
        if self.remaining == 0 {
            return None;
        }
        let output = match expr {
            Expr::Literal(value) => Some(value.clone()),
            Expr::Array(items) => Some(Value::Array(
                items
                    .iter()
                    .map(|item| self.expr(item, scope).unwrap_or(Value::Null))
                    .collect(),
            )),
            Expr::Fields(fields) => Some(self.selection(fields, scope)),
            // object literals share selection syntax but don't rebind $ or auto-map the input.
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
                let start = self.problems;
                let mut result = None;
                for (i, operand) in operands.iter().enumerate() {
                    let before = self.problems;
                    result = self.expr(operand, scope);
                    if result.as_ref().is_some_and(|v| {
                        !v.is_null() || *operator == Coalesce::Missing || i + 1 == operands.len()
                    }) {
                        // problems of the skipped operands don't count
                        self.problems = start + self.problems - before;
                        break;
                    }
                }
                result
            }
            Expr::Path(head, steps, fields) => self.path(head, steps, fields.as_deref(), scope),
        }?;
        charge(&output, &mut self.remaining, 0).then_some(output)
    }

    fn path(
        &mut self,
        head: &Head,
        steps: &[Step],
        fields: Option<&[Member]>,
        scope: Scope<'_>,
    ) -> Option<Value> {
        let local;
        let mut value = match head {
            Head::Dollar => Cow::Borrowed(scope.dollar),
            Head::At => Cow::Borrowed(scope.at),
            Head::Key(key) => self.key(
                Cow::Borrowed(scope.dollar),
                key,
                matches!(steps.first(), Some(Step::Optional)),
            )?,
            Head::Variable(name) => {
                local = self
                    .locals
                    .iter()
                    .rev()
                    .find(|(var, _)| var == name)
                    .map(|(_, value)| Rc::clone(value));
                let variables = self.variables;
                let Some(value) = local.as_deref().or_else(|| variables.get(name)) else {
                    self.problems += 1;
                    return None;
                };
                Cow::Borrowed(value)
            }
            Head::Expression(expr) | Head::Literal(expr) => Cow::Owned(self.expr(expr, scope)?),
        };
        let locals_start = self.locals.len();
        let result = (|| {
            for (index, step) in steps.iter().enumerate() {
                match step {
                    Step::Key(key) => {
                        value = self.key(
                            value,
                            key,
                            matches!(steps.get(index + 1), Some(Step::Optional)),
                        )?;
                    }
                    Step::Optional if value.is_null() => return None,
                    Step::Optional => {}
                    Step::Method(method, args) => {
                        value =
                            Cow::Owned(self.method(*method, args.as_deref(), scope.at(&value))?);
                        if !charge(&value, &mut self.remaining, 0) {
                            return None;
                        }
                    }
                    Step::UnknownMethod(..) => {
                        self.problems += 1;
                        return None;
                    }
                }
            }
            if let Some(fields) = fields {
                return Some(self.selection(fields, scope.at(&value)));
            }
            Some(value.into_owned())
        })();
        self.locals.truncate(locals_start);
        result
    }

    fn key<'value>(
        &mut self,
        input: Cow<'value, Value>,
        key: &str,
        optional: bool,
    ) -> Option<Cow<'value, Value>> {
        if let Value::Array(values) = input.as_ref() {
            return Some(Cow::Owned(Value::Array(
                values
                    .iter()
                    .map(|value| {
                        self.key(Cow::Borrowed(value), key, false)
                            .map_or(Value::Null, Cow::into_owned)
                    })
                    .collect(),
            )));
        }
        let report_missing = !optional || !input.is_object();
        let result = match input {
            Cow::Borrowed(input) => input.get(key).map(Cow::Borrowed),
            Cow::Owned(Value::Object(mut fields)) => fields.swap_remove(key).map(Cow::Owned),
            Cow::Owned(_) => None,
        };
        if result.is_none() && report_missing {
            self.problems += 1;
        }
        result
    }

    fn selection(&mut self, fields: &[Member], scope: Scope<'_>) -> Value {
        if self.remaining == 0 || self.array_depth >= 128 {
            self.remaining = 0;
            return Value::Null;
        }
        if let Value::Array(values) = scope.at {
            self.array_depth += 1;
            let output = values
                .iter()
                .map(|value| self.selection(fields, scope.at(value)))
                .collect();
            self.array_depth -= 1;
            return Value::Array(output);
        }
        let output = self.object(
            fields,
            Scope {
                dollar: scope.at,
                ..scope
            },
        );
        if !scope.at.is_object() && output.as_object().is_some_and(Map::is_empty) {
            return scope.at.clone();
        }
        output
    }

    fn object(&mut self, fields: &[Member], scope: Scope<'_>) -> Value {
        let mut result = Some(Map::new());
        for member in fields {
            let value = self.expr(&member.value, scope);
            if let Some(name) = &member.name {
                if let (Some(result), Some(value)) = (&mut result, value) {
                    self.merge_entry(result.entry(name.clone()), value);
                }
            } else if member.explicit_spread || matches!(&member.value, Expr::Path(_, _, Some(_))) {
                match value {
                    Some(Value::Object(source)) => {
                        if let Some(result) = &mut result {
                            for (key, value) in source {
                                self.merge_entry(result.entry(key), value);
                            }
                        }
                    }
                    Some(Value::Null) => result = None,
                    // spread needs an object or null
                    Some(_) | None => self.problems += 1,
                }
            } else {
                // an anonymous expression without a subselection must be the only member.
                let mut output = result.map_or(Value::Null, Value::Object);
                if let Some(value) = value {
                    self.merge(&mut output, value);
                }
                return output;
            }
        }
        result.map_or(Value::Null, Value::Object)
    }

    fn merge_entry(&mut self, entry: Entry<'_>, value: Value) {
        match entry {
            Entry::Vacant(entry) => {
                entry.insert(value);
            }
            Entry::Occupied(mut entry) => self.merge(entry.get_mut(), value),
        }
    }

    fn merge(&mut self, target: &mut Value, source: Value) {
        match (target, source) {
            (Value::Object(target), Value::Object(source)) => {
                for (key, value) in source {
                    self.merge_entry(target.entry(key), value);
                }
            }
            (Value::Array(target), Value::Array(source)) => {
                for (i, value) in source.into_iter().enumerate() {
                    if let Some(slot) = target.get_mut(i) {
                        self.merge(slot, value);
                    } else {
                        target.push(value);
                    }
                }
            }
            (Value::Null, _) => {}
            (target, Value::Null) => *target = Value::Null,
            (target, source) => {
                // lossy merge between different json types
                if std::mem::discriminant(target) != std::mem::discriminant(&source) {
                    self.problems += 1;
                }
                *target = source;
            }
        }
    }
}
