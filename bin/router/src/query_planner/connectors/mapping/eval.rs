use std::borrow::Cow;

use ahash::HashMap;
use sonic_rs::{JsonContainerTrait, Object, Value, ValueRef};

use super::value::{At, Documents, Fields, Json, ObjectBuilder, Val, View};
use super::{prune, Coalesce, Expr, FieldSet, Head, Member, Method, Selection, SelectionExt, Step};

/// Values supplied by the caller for named Connector variables, without their `$` prefix.
/// Evaluation never accesses the environment or request data directly.
pub(crate) struct Variables<'a, 'v> {
    base: Option<&'a Variables<'a, 'v>>,
    values: Vec<(&'static str, Val<'a, 'v>)>,
    /// Keeps the response and what `->jsonParse` returns, because the output can refer to them.
    pub(crate) documents: &'v Documents,
}

impl<'a, 'v> Variables<'a, 'v> {
    pub(crate) fn new(documents: &'v Documents) -> Self {
        Self {
            base: None,
            values: Vec::new(),
            documents,
        }
    }

    /// Borrows the current bindings. Variables inserted into the overlay shadow them
    /// without changing the original bindings or copying their values.
    pub(crate) fn overlay(&'a self, documents: &'v Documents) -> Self {
        Self {
            base: Some(self),
            values: Vec::new(),
            documents,
        }
    }

    /// Binds a variable, which these bindings can't have yet.
    pub(crate) fn insert(&mut self, name: &'static str, value: impl Into<Val<'a, 'v>>) {
        self.values.push((name, value.into()));
    }

    fn get(&self, name: &str) -> Option<At<'_, 'v>> {
        self.values
            .iter()
            .find(|(other, _)| *other == name)
            .map(|(_, value)| value.at())
            .or_else(|| self.base?.get(name))
    }
}

impl SelectionExt for Selection {
    fn apply<'a, 'v>(
        &'v self,
        input: At<'a, 'v>,
        variables: &'a Variables<'a, 'v>,
        problems: &mut usize,
    ) -> Result<Option<Json<'v>>, &'static str> {
        evaluate(self, input, variables, problems, false)
    }

    fn apply_event<'a, 'v>(
        &'v self,
        input: At<'a, 'v>,
        variables: &'a Variables<'a, 'v>,
    ) -> Option<Json<'v>> {
        if matches!(&self.0, Expr::Path(Head::Dollar, steps, None) if steps.is_empty()) {
            return Some(input.to_json());
        }
        let mut problems = 0;
        let value = evaluate(self, input, variables, &mut problems, true).ok()??;
        (problems == 0).then_some(value)
    }

    fn prune(&self, fields: &FieldSet) -> Self {
        Selection(prune::prune(&self.0, fields))
    }
}

fn evaluate<'a, 'v>(
    selection: &'v Selection,
    input: At<'a, 'v>,
    variables: &'a Variables<'a, 'v>,
    problems: &mut usize,
    partial_objects: bool,
) -> Result<Option<Json<'v>>, &'static str> {
    let mut eval = Eval {
        variables,
        remaining: 64 * 1024 * 1024,
        depth: 0,
        problems: 0,
        scanned: (&[], None),
        searched: HashMap::default(),
        partial_objects,
    };
    let value = eval.value(&selection.0, Scope::root(input));
    *problems += eval.problems;
    if eval.remaining == 0 {
        *problems += 1;
        return Err("Connector mapping evaluation limit exceeded");
    }
    Ok(value)
}

/// Budget for a method call or a predicate, which take time even if they don't copy anything.
pub(super) const CALL_COST: usize = 8;

/// Budget for a value that a mapping builds or refers to in its output, without its contents.
pub(super) const VALUE_COST: usize = size_of::<Json>();

/// How deep values can be nested, in the output and in anything built along the way.
const MAX_DEPTH: usize = 128;

/// A variable bound by `->as`, visible to the rest of its path.
struct Local<'a, 'v> {
    name: &'v str,
    value: Val<'a, 'v>,
    outer: Option<&'a Local<'a, 'v>>,
}

/// `'v` is how long documents and the mapping live, `'a` is for intermediate results.
#[derive(Clone, Copy)]
pub(super) struct Scope<'a, 'v> {
    pub(super) at: At<'a, 'v>,
    dollar: At<'a, 'v>,
    locals: Option<&'a Local<'a, 'v>>,
}

impl<'a, 'v> Scope<'a, 'v> {
    fn root(input: At<'a, 'v>) -> Self {
        Self {
            at: input,
            dollar: input,
            locals: None,
        }
    }

    pub(super) fn at(self, at: At<'a, 'v>) -> Self {
        Self { at, ..self }
    }

    fn local(self, name: &str) -> Option<At<'a, 'v>> {
        std::iter::successors(self.locals, |local| local.outer)
            .find(|local| local.name == name)
            .map(|local| local.value.at())
    }
}

/// Values are borrowed while they are only read, and become part of the output by reference if
/// they come from a document.
///
/// The budget still covers the whole size of what the output refers to, because each reference is
/// written out later. It also covers the work that produces no output, such as the comparisons of
/// `contains`, so it bounds memory and time.
pub(super) struct Eval<'a, 'v> {
    pub(super) variables: &'a Variables<'a, 'v>,
    pub(super) remaining: usize,
    depth: usize,
    pub(super) problems: usize,
    /// The list that `contains` last searched for a number, and its numbers once that happens
    /// again. A filter usually looks up every item in the same list.
    pub(super) scanned: (&'v [Value], Option<Vec<f64>>),
    /// How often each large object was searched, and its fields by name once that's worth it.
    searched: HashMap<*const Object, (usize, SearchIndex<'v>)>,
    /// Whether objects may lack fields and be null, like in events.
    partial_objects: bool,
}

type SearchIndex<'v> = Option<HashMap<&'v str, &'v Value>>;

/// Objects up to this size are always scanned.
const SCANNED_FIELDS: usize = 64;

/// How often a larger object is scanned before its fields are indexed, which takes about as long.
const SCANS_BEFORE_INDEX: usize = 8;

/// The size of the contents of a value, or `None` if they are nested more than `levels` deep.
fn document_size(value: &Value, levels: usize) -> Option<usize> {
    Some(match value.as_ref() {
        ValueRef::String(text) => text.len(),
        ValueRef::Array(items) if !items.is_empty() => {
            let levels = levels.checked_sub(1)?;
            let mut size = items.len() * size_of::<Value>();
            for item in items.as_slice() {
                size += document_size(item, levels)?;
            }
            size
        }
        ValueRef::Object(fields) if !fields.is_empty() => {
            let levels = levels.checked_sub(1)?;
            let mut size = fields.len() * size_of::<Value>();
            for (key, item) in fields.iter() {
                size += key.len() + document_size(item, levels)?;
            }
            size
        }
        _ => 0,
    })
}

impl<'e, 'v> Eval<'e, 'v> {
    #[inline(always)]
    pub(super) fn spend(&mut self, bytes: usize) -> Option<()> {
        self.remaining = self.remaining.saturating_sub(bytes);
        (self.remaining > 0).then_some(())
    }

    pub(super) fn fail<T>(&mut self) -> Option<T> {
        self.problems += 1;
        None
    }

    /// Charges for a copy of `value`, including everything that a document contributes to it.
    fn charge(&mut self, value: At<'_, '_>, depth: usize) -> Option<()> {
        // running out of levels also uses up the budget
        let Some(levels) = MAX_DEPTH.checked_sub(self.depth + depth) else {
            return self.spend(usize::MAX);
        };
        self.spend(VALUE_COST)?;
        match value {
            At::Doc(value) => self.spend(document_size(value, levels).unwrap_or(usize::MAX)),
            At::Built(Json::String(text)) => self.spend(text.len()),
            At::Built(Json::Array(items)) => items
                .iter()
                .try_for_each(|item| self.charge(item.at(), depth + 1)),
            At::Built(Json::Object(fields)) => fields.iter().try_for_each(|(key, item)| {
                self.spend(key.len())?;
                self.charge(item.at(), depth + 1)
            }),
            At::Built(_) => Some(()),
        }
    }

    pub(super) fn container(
        &mut self,
        build: impl FnOnce(&mut Self) -> Option<Json<'v>>,
    ) -> Option<Json<'v>> {
        if self.depth >= MAX_DEPTH {
            self.spend(usize::MAX)?;
        }
        self.spend(VALUE_COST)?;
        self.depth += 1;
        let result = build(self);
        self.depth -= 1;
        result
    }

    pub(super) fn array<T>(
        &mut self,
        items: impl ExactSizeIterator<Item = T>,
        mut map: impl FnMut(&mut Self, T) -> Option<Json<'v>>,
    ) -> Option<Json<'v>> {
        self.container(|eval| {
            let mut output = Vec::with_capacity(items.len());
            for item in items {
                output.push(match map(eval, item) {
                    Some(value) => value,
                    None => {
                        eval.spend(VALUE_COST)?;
                        Json::Null
                    }
                });
            }
            Some(Json::Array(output))
        })
    }

    pub(super) fn copy(&mut self, value: At<'_, 'v>) -> Option<Json<'v>> {
        self.charge(value, 0)?;
        Some(value.to_json())
    }

    pub(super) fn materialize(&mut self, value: Val<'_, 'v>) -> Option<Json<'v>> {
        match value {
            Val::Doc(value) => self.copy(At::Doc(value)),
            Val::Built(value) => self.copy(At::Built(value)),
            Val::Owned(value) => {
                // the others were charged when they were built. most scalars are only read by a
                // predicate, so they are charged once they end up in the output
                match &value {
                    Json::Array(_) | Json::Object(_) | Json::String(Cow::Owned(_)) => {}
                    Json::String(text) => self.spend(VALUE_COST + text.len())?,
                    _ => self.spend(VALUE_COST)?,
                }
                Some(value)
            }
        }
    }

    /// Ends a borrow of `source`, which is dropped or moved next. Returns `None` within `Some`
    /// when `result` is `source` itself, so that the caller can move it instead of copying it.
    fn detach<'a>(
        &mut self,
        result: Val<'_, 'v>,
        source: At<'_, 'v>,
    ) -> Option<Option<Val<'a, 'v>>> {
        Some(match (result, source) {
            (Val::Built(value), At::Built(source)) if std::ptr::eq(value, source) => None,
            (Val::Built(value), _) => Some(self.copy(At::Built(value))?.into()),
            (Val::Doc(value), _) => Some(Val::Doc(value)),
            (Val::Owned(value), _) => Some(Val::Owned(value)),
        })
    }

    /// Evaluates an expression whose value becomes part of the output.
    pub(super) fn value<'a>(&mut self, expr: &'v Expr, scope: Scope<'a, 'v>) -> Option<Json<'v>>
    where
        'e: 'a,
    {
        let value = self.expr(expr, scope)?;
        self.materialize(value)
    }

    #[inline]
    pub(super) fn expr<'a>(&mut self, expr: &'v Expr, scope: Scope<'a, 'v>) -> Option<Val<'a, 'v>>
    where
        'e: 'a,
    {
        // most arguments are a literal or `@`
        match expr {
            _ if self.remaining == 0 => None,
            Expr::Literal(value) => Some(Val::Owned(Json::from(value))),
            Expr::Path(Head::At, steps, None) if steps.is_empty() => Some(scope.at.into()),
            _ => self.compound(expr, scope),
        }
    }

    fn compound<'a>(&mut self, expr: &'v Expr, scope: Scope<'a, 'v>) -> Option<Val<'a, 'v>>
    where
        'e: 'a,
    {
        match expr {
            Expr::Literal(value) => Some(Json::from(value)),
            Expr::Array(items) => self.array(items.iter(), |eval, item| eval.value(item, scope)),
            Expr::Fields(fields) => self.selection(fields, scope),
            // object literals share selection syntax but don't rebind $ or auto-map the input.
            Expr::Object(fields) => self.container(|eval| eval.object(fields, scope)),
            Expr::LegacyObject(fields) => self.container(|eval| {
                let mut output = ObjectBuilder::with_capacity(fields.len());
                for member in fields {
                    if let Some(value) = eval.value(&member.value, scope) {
                        let name = member.name.as_ref().unwrap();
                        eval.spend(name.len())?;
                        output.insert(Cow::Borrowed(name), value);
                    }
                }
                Some(output.finish())
            }),
            Expr::Coalesce(operator, operands) => {
                let start = self.problems;
                let mut result = None;
                for (i, operand) in operands.iter().enumerate() {
                    let before = self.problems;
                    result = self.expr(operand, scope);
                    if result.as_ref().is_some_and(|value| {
                        *operator == Coalesce::Missing
                            || i + 1 == operands.len()
                            || !value.at().is_null()
                    }) {
                        // problems of the skipped operands don't count
                        self.problems = start + self.problems - before;
                        break;
                    }
                }
                return result;
            }
            Expr::Path(head, steps, fields) => {
                return self.path(head, steps, fields.as_deref(), scope);
            }
        }
        .map(Val::from)
    }

    fn path<'a>(
        &mut self,
        head: &'v Head,
        steps: &'v [Step],
        fields: Option<&'v [Member]>,
        scope: Scope<'a, 'v>,
    ) -> Option<Val<'a, 'v>>
    where
        'e: 'a,
    {
        let value = match head {
            Head::Dollar => scope.dollar.into(),
            Head::At => scope.at.into(),
            Head::Key(key) => self.key(
                scope.dollar.into(),
                key,
                matches!(steps.first(), Some(Step::Optional)),
            )?,
            Head::Variable(name) => {
                let variables = self.variables;
                let Some(value) = scope.local(name).or_else(|| variables.get(name)) else {
                    return self.fail();
                };
                value.into()
            }
            Head::Expression(expr) | Head::Literal(expr) => self.expr(expr, scope)?,
        };
        self.steps(value, steps, fields, scope)
    }

    fn steps<'a>(
        &mut self,
        mut value: Val<'a, 'v>,
        mut steps: &'v [Step],
        fields: Option<&'v [Member]>,
        scope: Scope<'a, 'v>,
    ) -> Option<Val<'a, 'v>>
    where
        'e: 'a,
    {
        while let Some((step, rest)) = steps.split_first() {
            steps = rest;
            let (method, args) = match step {
                Step::Key(key) => {
                    value = self.key(value, key, matches!(rest.first(), Some(Step::Optional)))?;
                    continue;
                }
                Step::Optional if value.at().is_null() => return None,
                Step::Optional => continue,
                Step::Method(method, args) => (*method, args.as_deref()),
                Step::UnknownMethod(..) => {
                    return self.fail();
                }
            };
            let input = match &value {
                Val::Doc(input) => At::Doc(input),
                Val::Built(input) => At::Built(input),
                Val::Owned(input) => {
                    let input = At::Built(input);
                    let (result, done) =
                        self.method_step(method, args, rest, fields, scope.at(input))?;
                    match self.detach(result, input)? {
                        Some(result) if done => return Some(result),
                        Some(result) => value = result,
                        None if done => return Some(value),
                        None => {}
                    }
                    continue;
                }
            };
            let (result, done) = self.method_step(method, args, rest, fields, scope.at(input))?;
            if done {
                return Some(result);
            }
            value = result;
        }
        match fields {
            Some(fields) => self.selection(fields, scope.at(value.at())).map(Val::from),
            None => Some(value),
        }
    }

    /// Applies a method to `scope.at`. Also returns whether that covered the rest of the path,
    /// which it does when the rest has to see a new local or can read a list without copying it.
    #[inline]
    fn method_step<'a>(
        &mut self,
        method: Method,
        args: Option<&'v [Expr]>,
        rest: &'v [Step],
        fields: Option<&'v [Member]>,
        scope: Scope<'a, 'v>,
    ) -> Option<(Val<'a, 'v>, bool)>
    where
        'e: 'a,
    {
        use Method::*;
        self.spend(CALL_COST)?;
        let result = match method {
            As | Filter | Slice => return self.method_and_rest(method, args, rest, fields, scope),
            Gt | Gte | Lt | Lte => self.order(method, args, scope),
            Add | Sub | Mul | Div | Mod => self.math(method, args, scope),
            _ => self.method(method, args, scope),
        };
        Some((result?, false))
    }

    fn method_and_rest<'a>(
        &mut self,
        method: Method,
        args: Option<&'v [Expr]>,
        rest: &'v [Step],
        fields: Option<&'v [Member]>,
        scope: Scope<'a, 'v>,
    ) -> Option<(Val<'a, 'v>, bool)>
    where
        'e: 'a,
    {
        let input = scope.at;
        let (all, list) = match method {
            Method::As => {
                let local = match args.unwrap_or_default() {
                    [Expr::Path(Head::Variable(name), steps, None), value @ ..]
                        if steps.is_empty() && value.len() <= 1 =>
                    {
                        let value = match value.first() {
                            Some(expr) => self.expr(expr, scope),
                            None => Some(input.into()),
                        };
                        value.map(|value| Local {
                            name,
                            value,
                            outer: scope.locals,
                        })
                    }
                    _ => self.fail(),
                };
                let inner = Scope {
                    locals: local.as_ref().or(scope.locals),
                    ..scope
                };
                let result = self.steps(input.into(), rest, fields, inner)?;
                let result = self.detach(result, input)?;
                return Some((result.unwrap_or(input.into()), true));
            }
            Method::Filter | Method::Slice => {
                let Some(items) = input.as_items() else {
                    return Some((self.method(method, args, scope)?, false));
                };
                let args = args.unwrap_or_default();
                let list = if method == Method::Filter {
                    self.filter(items.iter(), args, scope)?
                } else {
                    let (start, end) = self.bounds(args, items.len(), scope);
                    self.spend(end - start)?;
                    items.iter().skip(start).take(end - start).collect()
                };
                (items.len(), list)
            }
            _ => return Some((self.method(method, args, scope)?, false)),
        };
        if all == list.len() {
            return Some((input.into(), false));
        }
        Some((self.list(list, rest, fields, scope)?, true))
    }

    fn filter<'a>(
        &mut self,
        items: impl Iterator<Item = At<'a, 'v>>,
        args: &'v [Expr],
        scope: Scope<'a, 'v>,
    ) -> Option<Vec<At<'a, 'v>>>
    where
        'e: 'a,
    {
        let Some(expr) = args.first() else {
            return self.fail();
        };
        let mut output = Vec::new();
        let mut invalid = false;
        for item in items {
            self.spend(CALL_COST)?;
            let result = self.expr(expr, scope.at(item));
            if self.remaining == 0 {
                return None;
            }
            match result.and_then(|value| value.at().as_bool()) {
                Some(true) => output.push(item),
                Some(false) => {}
                None => {
                    // predicate must be a boolean
                    self.problems += 1;
                    invalid = true;
                }
            }
        }
        (!invalid).then_some(output)
    }

    /// Evaluates the rest of a path on items picked from a list, which are only copied when a
    /// step needs an actual JSON array.
    fn list<'a>(
        &mut self,
        mut items: Vec<At<'a, 'v>>,
        mut steps: &'v [Step],
        fields: Option<&'v [Member]>,
        scope: Scope<'a, 'v>,
    ) -> Option<Val<'a, 'v>>
    where
        'e: 'a,
    {
        while let Some((Step::Method(Method::Filter, args), rest)) = steps.split_first() {
            self.spend(CALL_COST)?;
            items = self.filter(
                items.into_iter(),
                args.as_deref().unwrap_or_default(),
                scope,
            )?;
            steps = rest;
        }
        if let ([], Some(fields)) = (steps, fields) {
            let output = self.array(items.into_iter(), |eval, item| {
                eval.selection(fields, scope.at(item))
            })?;
            return Some(output.into());
        }
        let (output, rest) = match steps.split_first() {
            Some((Step::Key(key), rest)) => (self.key_of_items(items.into_iter(), key)?, rest),
            Some((Step::Method(Method::Map, Some(args)), rest)) if !args.is_empty() => {
                let output = self.array(items.into_iter(), |eval, item| {
                    eval.value(&args[0], scope.at(item))
                })?;
                (output.into(), rest)
            }
            Some((Step::Method(Method::First, None), rest)) => ((*items.first()?).into(), rest),
            Some((Step::Method(Method::Last, None), rest)) => ((*items.last()?).into(), rest),
            Some((Step::Method(Method::Size, None), rest)) => {
                (Json::Number(items.len().into()).into(), rest)
            }
            _ => {
                let output = self.array(items.into_iter(), |eval, item| eval.copy(item))?;
                (output.into(), steps)
            }
        };
        self.steps(output, rest, fields, scope)
    }

    /// Looks up a field. A document object scans its fields, which is slow for large ones that are
    /// used as a map, such as `$.rows->map(@->as($row)->echo($.byId->get($row.id)))`.
    #[inline]
    pub(super) fn get<'a>(&mut self, fields: Fields<'a, 'v>, key: &str) -> Option<At<'a, 'v>> {
        match fields {
            Fields::Doc(object) if object.len() > SCANNED_FIELDS => {
                self.get_from_large(object, key).map(At::Doc)
            }
            _ => fields.get(key),
        }
    }

    #[inline(never)]
    fn get_from_large(&mut self, object: &'v Object, key: &str) -> Option<&'v Value> {
        let (searches, index) = self.searched.entry(object).or_default();
        *searches += 1;
        if *searches <= SCANS_BEFORE_INDEX {
            return object.get(&key);
        }
        let index = index.get_or_insert_with(|| {
            let mut index = HashMap::default();
            for (key, value) in object.iter() {
                // like a scan, which finds the first of repeated keys
                index.entry(key).or_insert(value);
            }
            index
        });
        index.get(key).copied()
    }

    fn key<'a>(&mut self, input: Val<'a, 'v>, key: &str, optional: bool) -> Option<Val<'a, 'v>> {
        let (result, is_object) = match input {
            Val::Doc(value) => match value.as_object() {
                Some(fields) => (self.get(Fields::Doc(fields), key).map(Val::from), true),
                None => match value.as_array() {
                    Some(items) => return self.key_of_items(items.iter().map(At::Doc), key),
                    None => (None, false),
                },
            },
            Val::Built(value) => match value.at().view() {
                View::Array(items) => return self.key_of_items(items.iter(), key),
                View::Object(fields) => (self.get(fields, key).map(Val::from), true),
                _ => (None, false),
            },
            Val::Owned(Json::Array(items)) => {
                return self.key_of_items(items.iter().map(Json::at), key);
            }
            Val::Owned(Json::Object(fields)) => {
                let field = fields.into_iter().find(|(name, _)| name == key);
                (field.map(|(_, value)| value.into()), true)
            }
            Val::Owned(_) => (None, false),
        };
        if result.is_none() && !((optional || self.partial_objects) && is_object) {
            self.problems += 1;
        }
        result
    }

    fn key_of_items<'a, 'i>(
        &mut self,
        items: impl ExactSizeIterator<Item = At<'i, 'v>>,
        key: &str,
    ) -> Option<Val<'a, 'v>>
    where
        'v: 'i,
    {
        self.array(items, |eval, item| {
            let value = eval.key(item.into(), key, false)?;
            eval.materialize(value)
        })
        .map(Val::from)
    }

    fn selection<'a>(&mut self, fields: &'v [Member], scope: Scope<'a, 'v>) -> Option<Json<'v>>
    where
        'e: 'a,
    {
        let is_object = match scope.at.view() {
            View::Array(items) => {
                return self.array(items.iter(), |eval, value| {
                    eval.selection(fields, scope.at(value))
                });
            }
            View::Null if self.partial_objects => return self.copy(scope.at),
            View::Object(_) => true,
            _ => false,
        };
        let output = self.container(|eval| {
            eval.object(
                fields,
                Scope {
                    dollar: scope.at,
                    ..scope
                },
            )
        })?;
        if !is_object && matches!(&output, Json::Object(fields) if fields.is_empty()) {
            return self.copy(scope.at);
        }
        Some(output)
    }

    fn object<'a>(&mut self, fields: &'v [Member], scope: Scope<'a, 'v>) -> Option<Json<'v>>
    where
        'e: 'a,
    {
        let mut result = Some(ObjectBuilder::with_capacity(fields.len()));
        for member in fields {
            let value = self.value(&member.value, scope);
            if let Some(name) = &member.name {
                if let (Some(result), Some(value)) = (&mut result, value) {
                    self.spend(name.len())?;
                    self.merge_entry(result, Cow::Borrowed(name), value);
                }
            } else if member.explicit_spread || matches!(&member.value, Expr::Path(_, _, Some(_))) {
                match value.as_ref().map(|value| value.at().view()) {
                    Some(View::Object(_)) => {
                        if let (Some(result), Some(value)) = (&mut result, value) {
                            for (key, value) in value.into_fields() {
                                self.merge_entry(result, key, value);
                            }
                        }
                    }
                    Some(View::Null) => result = None,
                    // spread needs an object or null
                    _ => self.problems += 1,
                }
            } else {
                // an anonymous expression without a subselection must be the only member.
                let mut output = result.map_or(Json::Null, ObjectBuilder::finish);
                if let Some(value) = value {
                    self.merge(&mut output, value);
                }
                return Some(output);
            }
        }
        Some(result.map_or(Json::Null, ObjectBuilder::finish))
    }

    fn merge_entry(&mut self, target: &mut ObjectBuilder<'v>, key: Cow<'v, str>, value: Json<'v>) {
        if let Some((target, value)) = target.entry(key, value) {
            self.merge(target, value);
        }
    }

    fn merge(&mut self, target: &mut Json<'v>, source: Json<'v>) {
        match (target.at().view(), source.at().view()) {
            (View::Object(fields), View::Object(_)) => {
                if fields.len() == 0 {
                    *target = source;
                    return;
                }
                let fields = std::mem::replace(target, Json::Null).into_fields();
                let mut merged = ObjectBuilder::from(fields);
                for (key, value) in source.into_fields() {
                    self.merge_entry(&mut merged, key, value);
                }
                *target = merged.finish();
            }
            (View::Array(_), View::Array(_)) => {
                let mut items = std::mem::replace(target, Json::Null).into_items();
                for (i, value) in source.into_items().into_iter().enumerate() {
                    if let Some(slot) = items.get_mut(i) {
                        self.merge(slot, value);
                    } else {
                        items.push(value);
                    }
                }
                *target = Json::Array(items);
            }
            (View::Null, _) => {}
            (_, View::Null) => *target = Json::Null,
            (left, right) => {
                // lossy merge between different json types
                if std::mem::discriminant(&left) != std::mem::discriminant(&right) {
                    self.problems += 1;
                }
                *target = source;
            }
        }
    }
}
