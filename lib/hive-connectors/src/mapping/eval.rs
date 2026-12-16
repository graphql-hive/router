use std::borrow::Cow;
use std::collections::HashMap;
use std::rc::Rc;

use serde_json::{map::Entry, Map, Value};

use super::{Coalesce, Expr, Head, Member, Selection, Step};

/// Values supplied by the caller for named Connector variables, without their `$` prefix.
/// Evaluation never accesses the environment or request data directly.
#[derive(Clone, Default)]
pub struct Variables<'a> {
    base: Option<&'a Variables<'a>>,
    values: HashMap<String, Cow<'a, Value>>,
}

impl<'a> Variables<'a> {
    /// Borrows the current bindings. Variables inserted into the overlay shadow them
    /// without changing the original bindings or copying their values.
    pub fn overlay(&self) -> Variables<'_> {
        Variables {
            base: Some(self),
            values: HashMap::new(),
        }
    }

    /// Binds a variable to an owned JSON value, replacing any previous binding.
    pub fn insert(&mut self, name: String, value: Value) {
        self.values.insert(name, Cow::Owned(value));
    }

    /// Binds a variable without copying its value, replacing any previous binding.
    pub fn insert_borrowed(&mut self, name: String, value: &'a Value) {
        self.values.insert(name, Cow::Borrowed(value));
    }

    fn get(&self, name: &str) -> Option<&Value> {
        self.values
            .get(name)
            .map(Cow::as_ref)
            .or_else(|| self.base?.get(name))
    }
}

impl<const N: usize> From<[(String, Value); N]> for Variables<'_> {
    fn from(values: [(String, Value); N]) -> Self {
        Self {
            base: None,
            values: HashMap::from(values.map(|(name, value)| (name, Cow::Owned(value)))),
        }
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
            depth: 0,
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
    pub(super) remaining: usize,
    depth: usize,
    pub(super) problems: usize,
}

impl Eval<'_> {
    pub(super) fn spend(&mut self, bytes: usize) -> Option<()> {
        self.remaining = self.remaining.saturating_sub(bytes);
        (self.remaining > 0).then_some(())
    }

    // charge materialized values, including repeated copies of a local and stringified json
    // only walk new trees. moving a child into its parent doesn't copy it.
    pub(super) fn charge(&mut self, value: &Value, depth: usize) -> Option<()> {
        if self.depth + depth > 128 {
            self.remaining = 0;
            return None;
        }
        self.spend(size_of::<Value>())?;
        match value {
            Value::Array(items) => {
                for item in items {
                    self.charge(item, depth + 1)?;
                }
            }
            Value::Object(fields) => {
                for (key, item) in fields {
                    self.spend(key.len())?;
                    self.charge(item, depth + 1)?;
                }
            }
            Value::String(text) => self.spend(text.len())?,
            _ => {}
        }
        Some(())
    }

    pub(super) fn container(
        &mut self,
        build: impl FnOnce(&mut Self) -> Option<Value>,
    ) -> Option<Value> {
        if self.depth >= 128 {
            self.remaining = 0;
            return None;
        }
        self.spend(size_of::<Value>())?;
        self.depth += 1;
        let result = build(self);
        self.depth -= 1;
        result
    }

    pub(super) fn array<T>(
        &mut self,
        items: &[T],
        mut map: impl FnMut(&mut Self, &T) -> Option<Value>,
    ) -> Option<Value> {
        self.container(|eval| {
            let mut output = Vec::new();
            for item in items {
                output.push(map(eval, item).or_else(|| eval.copy(&Value::Null))?);
            }
            Some(Value::Array(output))
        })
    }

    pub(super) fn copy(&mut self, value: &Value) -> Option<Value> {
        self.charge(value, 0)?;
        Some(value.clone())
    }

    fn materialize(&mut self, value: Cow<'_, Value>) -> Option<Value> {
        match value {
            Cow::Borrowed(value) => self.copy(value),
            Cow::Owned(value) => Some(value),
        }
    }

    pub(super) fn bind_local(&mut self, name: String, value: Value) {
        self.locals.push((name, Rc::new(value)));
    }

    pub(super) fn expr(&mut self, expr: &Expr, scope: Scope<'_>) -> Option<Value> {
        if self.remaining == 0 {
            return None;
        }
        match expr {
            Expr::Literal(value) => self.copy(value),
            Expr::Array(items) => self.array(items, |eval, item| eval.expr(item, scope)),
            Expr::Fields(fields) => self.selection(fields, scope),
            // object literals share selection syntax but don't rebind $ or auto-map the input.
            Expr::Object(fields) => self.container(|eval| eval.object(fields, scope)),
            Expr::LegacyObject(fields) => self.container(|eval| {
                let mut output = Map::new();
                for member in fields {
                    if let Some(value) = eval.expr(&member.value, scope) {
                        let name = member.name.as_ref().unwrap();
                        eval.spend(name.len())?;
                        output.insert(name.clone(), value);
                    }
                }
                Some(Value::Object(output))
            }),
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
        }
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
                    }
                    Step::UnknownMethod(..) => {
                        self.problems += 1;
                        return None;
                    }
                }
            }
            if let Some(fields) = fields {
                return self.selection(fields, scope.at(&value));
            }
            self.materialize(value)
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
            return self
                .array(values, |eval, item| {
                    let value = eval.key(Cow::Borrowed(item), key, false)?;
                    eval.materialize(value)
                })
                .map(Cow::Owned);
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

    fn selection(&mut self, fields: &[Member], scope: Scope<'_>) -> Option<Value> {
        if let Value::Array(values) = scope.at {
            return self.array(values, |eval, value| {
                eval.selection(fields, scope.at(value))
            });
        }
        let output = self.container(|eval| {
            eval.object(
                fields,
                Scope {
                    dollar: scope.at,
                    ..scope
                },
            )
        })?;
        if !scope.at.is_object() && output.as_object().is_some_and(Map::is_empty) {
            if let Value::String(text) = scope.at {
                self.spend(text.len())?;
            }
            return Some(scope.at.clone());
        }
        Some(output)
    }

    fn object(&mut self, fields: &[Member], scope: Scope<'_>) -> Option<Value> {
        let mut result = Some(Map::new());
        for member in fields {
            let value = self.expr(&member.value, scope);
            if let Some(name) = &member.name {
                if let (Some(result), Some(value)) = (&mut result, value) {
                    self.spend(name.len())?;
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
                return Some(output);
            }
        }
        Some(result.map_or(Value::Null, Value::Object))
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
