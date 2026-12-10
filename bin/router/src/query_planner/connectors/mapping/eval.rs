use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use serde_json::{map::Entry, Map, Value};

use super::{Coalesce, Expr, Head, Member, Selection, Step};

/// Values supplied by the caller for named Connector variables, without their `$` prefix.
/// Evaluation never accesses the environment or request data directly.
#[derive(Clone, Default)]
pub struct Variables<'a>(HashMap<String, Cow<'a, Value>>);

impl<'a> Variables<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: String, value: Value) {
        self.0.insert(name, Cow::Owned(value));
    }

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
    pub extensions: Option<Value>,
}

impl Selection {
    /// Evaluates this selection. Missing output is `None`, distinct from JSON null.
    pub fn apply(&self, input: &Value, variables: &Variables<'_>) -> (Option<Value>, Vec<Problem>) {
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

pub(super) enum InputPath<'a> {
    Root,
    Variable(&'a str),
    Key(&'a Self, &'a str),
    Index(&'a Self, usize),
    Steps(&'a Self, &'a [Step]),
}

impl InputPath<'_> {
    fn append(&self, path: &mut Vec<Value>) {
        match self {
            Self::Root => {}
            Self::Variable(name) => path.push(Value::from(format!("${name}"))),
            Self::Key(parent, key) => {
                parent.append(path);
                path.push(Value::from(*key));
            }
            Self::Index(parent, i) => {
                parent.append(path);
                path.push(Value::from(*i));
            }
            Self::Steps(parent, steps) => {
                parent.append(path);
                for step in *steps {
                    match step {
                        Step::Key(key) => path.push(Value::from(key.as_str())),
                        Step::Method(method, _) => {
                            path.push(Value::from(format!("->{}", method.name())))
                        }
                        Step::UnknownMethod(name, _) => path.push(Value::from(format!("->{name}"))),
                        Step::Optional => {}
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    pub(super) at: &'a Value,
    pub(super) input_path: &'a InputPath<'a>,
    dollar: &'a Value,
    dollar_path: &'a InputPath<'a>,
}

impl<'a> Scope<'a> {
    fn root(input: &'a Value) -> Self {
        Self {
            at: input,
            dollar: input,
            input_path: &InputPath::Root,
            dollar_path: &InputPath::Root,
        }
    }

    pub(super) fn at(self, at: &'a Value, input_path: &'a InputPath<'a>) -> Self {
        Self {
            at,
            input_path,
            ..self
        }
    }
}

pub(super) struct Eval<'a> {
    variables: &'a Variables<'a>,
    locals: Vec<(String, Rc<Value>)>,
    problems: Vec<Problem>,
}

impl Eval<'_> {
    pub(super) fn bind_local(&mut self, name: String, value: Value) {
        self.locals.push((name, Rc::new(value)));
    }

    pub(super) fn problem_checkpoint(&self) -> usize {
        self.problems.len()
    }

    pub(super) fn problem(
        &mut self,
        kind: ProblemKind,
        message: impl Into<String>,
        input_path: &InputPath<'_>,
    ) {
        self.problem_with_extensions(kind, message, input_path, None);
    }

    pub(super) fn problem_with_extensions(
        &mut self,
        kind: ProblemKind,
        message: impl Into<String>,
        input_path: &InputPath<'_>,
        extensions: Option<Value>,
    ) {
        let mut path = Vec::new();
        input_path.append(&mut path);
        self.problems.push(Problem {
            kind,
            message: message.into(),
            input_path: path,
            output_path: Vec::new(),
            extensions,
        });
    }

    pub(super) fn prepend_output(&mut self, start: usize, segment: impl Into<Value>) {
        let mut projected = self.problems[start..]
            .iter_mut()
            .filter(|problem| matches!(problem.kind, ProblemKind::Error | ProblemKind::Warning))
            .peekable();
        if projected.peek().is_some() {
            let segment = segment.into();
            for problem in projected {
                problem.output_path.insert(0, segment.clone());
            }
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
                        self.problems
                            .extend(earlier.into_iter().filter(|p| p.kind == ProblemKind::Error));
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
        let local;
        let head_path;
        let (mut value, base) = match head {
            Head::Dollar => (Cow::Borrowed(scope.dollar), scope.dollar_path),
            Head::At => (Cow::Borrowed(scope.at), scope.input_path),
            Head::Key(key) => {
                let value = self.key(
                    Cow::Borrowed(scope.dollar),
                    key,
                    scope.dollar_path,
                    matches!(steps.first(), Some(Step::Optional)),
                )?;
                head_path = InputPath::Key(scope.dollar_path, key);
                (value, &head_path)
            }
            Head::Variable(name) => {
                local = self
                    .locals
                    .iter()
                    .rev()
                    .find(|(var, _)| var == name)
                    .map(|(_, value)| Rc::clone(value));
                let variables = self.variables;
                let Some(value) = local.as_deref().or_else(|| variables.get(name)) else {
                    self.problem(
                        ProblemKind::Mapping,
                        format!("variable ${name} not found"),
                        scope.input_path,
                    );
                    return None;
                };
                head_path = InputPath::Variable(name);
                (Cow::Borrowed(value), &head_path)
            }
            Head::Expression(expr) | Head::Literal(expr) => {
                (Cow::Owned(self.expr(expr, scope)?), scope.input_path)
            }
        };
        let locals_start = self.locals.len();
        let result = (|| {
            for (index, step) in steps.iter().enumerate() {
                match step {
                    Step::Key(key) => {
                        let path = InputPath::Steps(base, &steps[..index]);
                        value = self.key(
                            value,
                            key,
                            &path,
                            matches!(steps.get(index + 1), Some(Step::Optional)),
                        )?;
                    }
                    Step::Optional if value.is_null() => return None,
                    Step::Optional => {}
                    Step::Method(method, args) => {
                        let path = InputPath::Steps(base, &steps[..=index]);
                        value = Cow::Owned(self.method(
                            *method,
                            args.as_deref(),
                            scope.at(&value, &path),
                        )?);
                    }
                    Step::UnknownMethod(name, _) => {
                        self.problem(
                            ProblemKind::Mapping,
                            format!("Method ->{name} not found"),
                            &InputPath::Steps(base, &steps[..=index]),
                        );
                        return None;
                    }
                }
            }
            if let Some(fields) = fields {
                let path = InputPath::Steps(base, steps);
                return Some(self.selection(fields, scope.at(&value, &path)));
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
        path: &InputPath<'_>,
        optional: bool,
    ) -> Option<Cow<'value, Value>> {
        if let Value::Array(values) = input.as_ref() {
            return Some(Cow::Owned(Value::Array(
                values
                    .iter()
                    .enumerate()
                    .map(|(i, value)| {
                        let path = InputPath::Index(path, i);
                        self.key(Cow::Borrowed(value), key, &path, false)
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
            self.problem(
                ProblemKind::Mapping,
                format!("property '{key}' not found"),
                &InputPath::Key(path, key),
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
                        let path = InputPath::Index(scope.input_path, i);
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
        let mut result = Some(Map::new());
        for member in fields {
            let start = self.problems.len();
            let value = self.expr(&member.value, scope);
            if let Some(name) = &member.name {
                self.prepend_output(start, name.as_str());
                if let (Some(result), Some(value)) = (&mut result, value) {
                    self.merge_entry(result.entry(name.clone()), value, scope.input_path);
                }
            } else if member.explicit_spread || matches!(&member.value, Expr::Path(_, _, Some(_))) {
                match value {
                    Some(Value::Object(source)) => {
                        if let Some(result) = &mut result {
                            for (key, value) in source {
                                self.merge_entry(result.entry(key), value, scope.input_path);
                            }
                        }
                    }
                    Some(Value::Null) => result = None,
                    Some(_) => self.problem(
                        ProblemKind::Mapping,
                        "spread requires an object or null",
                        scope.input_path,
                    ),
                    None => self.problem(
                        ProblemKind::Mapping,
                        "spread produced no value",
                        scope.input_path,
                    ),
                }
            } else {
                // an anonymous expression without a subselection must be the only member.
                let mut output = result.map_or(Value::Null, Value::Object);
                if let Some(value) = value {
                    self.merge(&mut output, value, scope.input_path);
                }
                return output;
            }
        }
        result.map_or(Value::Null, Value::Object)
    }

    fn merge_entry(&mut self, entry: Entry<'_>, value: Value, path: &InputPath<'_>) {
        match entry {
            Entry::Vacant(entry) => {
                entry.insert(value);
            }
            Entry::Occupied(mut entry) => self.merge(entry.get_mut(), value, path),
        }
    }

    fn merge(&mut self, target: &mut Value, source: Value, path: &InputPath<'_>) {
        match (target, source) {
            (Value::Object(target), Value::Object(source)) => {
                for (key, value) in source {
                    self.merge_entry(target.entry(key), value, path);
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
}
